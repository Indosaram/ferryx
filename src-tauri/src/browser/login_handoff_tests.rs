//! Security, isolation, memory-only, reload-classifier, route, and CLI tests for single-site
//! login handoff (plan todo 15).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::presence::{Presence, PresenceError, PresenceMethod};
use keyferryx_core::store::{Device, UnixSeconds};
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;

use crate::browser::login_handoff::*;
use crate::browser::state_cookies::PersistedCookie;
use crate::cli::browser_login::{parse_browser_login_cli, BrowserLoginCliCommand};
use crate::remote::auth::{DeviceAccessScope, DevicePermission};
use crate::remote::machine_protocol::ErrorEnvelope;
use crate::remote::server::create_remote_router;
use crate::remote::state::RemoteGatewayState;
use crate::terminal::TerminalService;
use crate::vault::broker_host::{VaultBrokerHost, VaultBrokerSlot};
use crate::vault::remote_approval::{RemoteApprovalError, VaultDeviceVerifier};
use crate::worktree::WorkspaceRegistry;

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

struct MapDeviceVerifier {
    devices: Mutex<HashMap<String, [u8; 32]>>,
}

impl MapDeviceVerifier {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            devices: Mutex::new(HashMap::new()),
        })
    }

    fn trust(&self, identity: &Identity) {
        self.devices.lock().insert(
            identity.device_id().to_string(),
            identity.verifying_key().to_bytes(),
        );
    }

    fn revoke(&self, identity: &Identity) {
        self.devices
            .lock()
            .remove(&identity.device_id().to_string());
    }
}

impl VaultDeviceVerifier for MapDeviceVerifier {
    fn active_device_ed25519_pub(
        &self,
        device_id: &str,
    ) -> Result<Option<[u8; 32]>, RemoteApprovalError> {
        Ok(self.devices.lock().get(device_id).copied())
    }
}

struct FakeBrowserAdapter {
    export_calls: AtomicUsize,
    import_calls: AtomicUsize,
    exported_state: Mutex<Option<ExportedSiteState>>,
    imported_payloads: Mutex<Vec<LoginHandoffPayload>>,
    reload_inspection: Mutex<Option<ReloadInspection>>,
}

impl FakeBrowserAdapter {
    fn new(exported: Option<ExportedSiteState>, inspection: Option<ReloadInspection>) -> Arc<Self> {
        Arc::new(Self {
            export_calls: AtomicUsize::new(0),
            import_calls: AtomicUsize::new(0),
            exported_state: Mutex::new(exported),
            imported_payloads: Mutex::new(Vec::new()),
            reload_inspection: Mutex::new(inspection),
        })
    }

    fn export_calls(&self) -> usize {
        self.export_calls.load(Ordering::SeqCst)
    }

    fn import_calls(&self) -> usize {
        self.import_calls.load(Ordering::SeqCst)
    }

    fn take_imported(&self) -> Vec<LoginHandoffPayload> {
        std::mem::take(&mut *self.imported_payloads.lock())
    }
}

impl LoginHandoffBrowserAdapter for FakeBrowserAdapter {
    fn export_tab_state<'a>(
        &'a self,
        browser_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ExportedSiteState, LoginHandoffError>> + Send + 'a>>
    {
        let browser_id = browser_id.to_owned();
        Box::pin(async move {
            self.export_calls.fetch_add(1, Ordering::SeqCst);
            let Some(state) = self.exported_state.lock().clone() else {
                return Err(LoginHandoffError::NotFound(browser_id));
            };
            if is_private_profile_id(&state.profile_id) {
                return Err(LoginHandoffError::PrivateRefused);
            }
            Ok(state)
        })
    }

    fn import_and_reload<'a>(
        &'a self,
        payload: LoginHandoffPayload,
    ) -> Pin<Box<dyn Future<Output = Result<ImportedReloadSummary, LoginHandoffError>> + Send + 'a>>
    {
        Box::pin(async move {
            self.import_calls.fetch_add(1, Ordering::SeqCst);
            if is_private_profile_id(&payload.profile_id) {
                return Err(LoginHandoffError::PrivateRefused);
            }
            let initial_url = payload.tab_url.clone();
            let tab_id = payload.tab_id.clone();
            self.imported_payloads.lock().push(payload);
            let inspection =
                self.reload_inspection
                    .lock()
                    .clone()
                    .unwrap_or_else(|| ReloadInspection {
                        initial_url: initial_url.clone(),
                        final_url: initial_url,
                        status_code: Some(200),
                        has_password_field_after_reload: false,
                    });
            Ok(ImportedReloadSummary {
                browser_id: Some("target-browser-1".to_owned()),
                tab_id,
                inspection,
            })
        })
    }
}

struct DirectHttpTransport {
    target_device: Device,
    target_label: String,
    target_url: String,
    bearer_token: String,
    http: reqwest::Client,
    posted_bundles: Mutex<Vec<LoginHandoffBundle>>,
}

impl DirectHttpTransport {
    fn new(
        target_device: Device,
        target_label: &str,
        base_url: &str,
        bearer_token: &str,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(10))
            .build()
            .expect("http client");
        Arc::new(Self {
            target_device,
            target_label: target_label.to_owned(),
            target_url: format!("{base_url}{LOGIN_HANDOFF_ROUTE}"),
            bearer_token: bearer_token.to_owned(),
            http,
            posted_bundles: Mutex::new(Vec::new()),
        })
    }
}

impl LoginHandoffTransport for DirectHttpTransport {
    fn resolve_target_device<'a>(
        &'a self,
        _target_host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(String, Device), LoginHandoffError>> + Send + 'a>>
    {
        let label = self.target_label.clone();
        let d = &self.target_device;
        let device = Device {
            device_id: d.device_id,
            x25519_recipient: d.x25519_recipient.clone(),
            ed25519_pub: d.ed25519_pub,
            name: d.name.clone(),
            added_at: d.added_at,
            revoked_at: d.revoked_at,
        };
        Box::pin(async move { Ok((label, device)) })
    }

    fn post_bundle<'a>(
        &'a self,
        _target_host: &'a str,
        bundle: &'a LoginHandoffBundle,
    ) -> Pin<Box<dyn Future<Output = Result<LoginHandoffResult, LoginHandoffError>> + Send + 'a>>
    {
        self.posted_bundles.lock().push(bundle.clone());
        let http = self.http.clone();
        let url = self.target_url.clone();
        let token = self.bearer_token.clone();
        let body = serde_json::to_vec(bundle).expect("serialize bundle");
        Box::pin(async move {
            let resp = http
                .post(&url)
                .bearer_auth(&token)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .map_err(|e| LoginHandoffError::Transport(e.to_string()))?;
            let status = resp.status();
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| LoginHandoffError::Transport(e.to_string()))?;
            if status.is_success() {
                return serde_json::from_slice::<LoginHandoffResult>(&bytes)
                    .map_err(|e| LoginHandoffError::InvalidRequest(e.to_string()));
            }
            let env: ErrorEnvelope = serde_json::from_slice(&bytes)
                .map_err(|_| LoginHandoffError::Transport(format!("HTTP {status}")))?;
            Err(match env.error.code.as_str() {
                LOGIN_HANDOFF_PRIVATE_REFUSED => LoginHandoffError::PrivateRefused,
                LOGIN_HANDOFF_EXPIRED => LoginHandoffError::Expired,
                LOGIN_HANDOFF_REPLAYED => LoginHandoffError::Replayed,
                LOGIN_HANDOFF_WRONG_TARGET => LoginHandoffError::WrongTarget,
                LOGIN_HANDOFF_SELF_SIGNED => LoginHandoffError::SelfSigned,
                LOGIN_HANDOFF_UNTRUSTED_SIGNER => LoginHandoffError::UntrustedSigner,
                LOGIN_HANDOFF_BAD_SIGNATURE => LoginHandoffError::BadSignature,
                LOGIN_HANDOFF_DECRYPT_FAILED => LoginHandoffError::DecryptFailed,
                LOGIN_HANDOFF_DOMAIN_MISMATCH => LoginHandoffError::DomainMismatch,
                LOGIN_HANDOFF_FORBIDDEN_TRANSPORT => LoginHandoffError::ForbiddenTransport,
                other => LoginHandoffError::Transport(other.to_owned()),
            })
        })
    }
}

fn make_tempdir(prefix: &str) -> tempfile::TempDir {
    #[cfg(unix)]
    {
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("short unix tempdir")
    }
    #[cfg(not(unix))]
    {
        let _ = prefix;
        tempfile::tempdir().expect("tempdir")
    }
}

fn make_identity() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("identity")
}

fn make_device(identity: &Identity, name: &str) -> Device {
    Device {
        device_id: identity.device_id(),
        x25519_recipient: identity.recipient(),
        ed25519_pub: identity.verifying_key().to_bytes(),
        name: name.to_owned(),
        added_at: UnixSeconds::new(1),
        revoked_at: None,
    }
}

fn make_cookie(name: &str, value: &str, domain: Option<&str>) -> PersistedCookie {
    PersistedCookie {
        name: name.to_owned(),
        value: value.to_owned(),
        domain: domain.map(str::to_owned),
        path: Some("/".to_owned()),
        expires_unix: None,
        secure: true,
        http_only: true,
        same_site: Some("lax".to_owned()),
    }
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = entry.metadata() {
                let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
                if meta.is_dir() {
                    walk(base, &path, out);
                } else if meta.is_file() {
                    let bytes = std::fs::read(&path).unwrap_or_default();
                    let digest = Sha256::digest(&bytes).to_vec();
                    out.insert(rel, digest);
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn tree_contains_bytes(root: &Path, needle: &[u8]) -> bool {
    fn walk(dir: &Path, needle: &[u8]) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = entry.metadata() {
                if meta.is_dir() && walk(&path, needle) {
                    return true;
                }
                if meta.is_file() {
                    if let Ok(bytes) = std::fs::read(&path) {
                        if bytes.windows(needle.len()).any(|w| w == needle) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
    walk(root, needle)
}

struct NodeFixture {
    dir: tempfile::TempDir,
    state: Arc<RemoteGatewayState>,
    vault: Arc<VaultBrokerSlot>,
    identity: Identity,
    presence: Arc<CountingPresence>,
    verifier: Arc<MapDeviceVerifier>,
    clock: Arc<AtomicI64>,
    base: String,
    http: reqwest::Client,
    machine_control_token: String,
    stop: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<()>>,
}

impl NodeFixture {
    async fn start(prefix: &str, presence_approvals: usize) -> Self {
        let dir = make_tempdir(prefix);
        let vault_home = dir.path().join("vault");
        let runtime = dir.path().join("rt");
        std::fs::create_dir_all(&vault_home).expect("vault dir");
        std::fs::create_dir_all(&runtime).expect("runtime dir");

        let clock = Arc::new(AtomicI64::new(1_760_000_000));
        let presence = CountingPresence::new(presence_approvals);
        let mem_store = Arc::new(MemoryStore::default());
        let host = VaultBrokerHost::start_in_with_identity(
            vault_home,
            runtime,
            Arc::clone(&presence) as Arc<dyn Presence>,
            Duration::ZERO,
            Arc::clone(&mem_store)
                as Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync>,
        )
        .await;
        assert!(host.status().ready, "vault broker must start ready");
        let vault = Arc::new(VaultBrokerSlot::new());
        vault.publish(host).await;
        let identity = vault.load_identity_async().await.expect("identity");

        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            None,
            Some(dir.path().join("auth.json")),
        ));
        state.set_vault_broker(Arc::clone(&vault));
        let verifier = MapDeviceVerifier::new();
        state
            .login_handoff()
            .set_device_verifier(Arc::clone(&verifier) as Arc<dyn VaultDeviceVerifier>);
        let clock_ref = Arc::clone(&clock);
        state
            .login_handoff()
            .set_clock(Arc::new(move || clock_ref.load(Ordering::SeqCst)));

        let pin = state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .expect("issue machine control grant");
        let (machine_control_token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "paired-desktop")
            .expect("exchange machine control grant");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let (stop, stop_rx) = oneshot::channel();
        let router = create_remote_router(Arc::clone(&state));
        let server = tokio::spawn(async move {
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
            dir,
            state,
            vault,
            identity,
            presence,
            verifier,
            clock,
            base,
            http,
            machine_control_token,
            stop: Some(stop),
            server: Some(server),
        }
    }

    fn device(&self, name: &str) -> Device {
        make_device(&self.identity, name)
    }

    async fn shutdown(mut self) {
        self.vault.stop().await;
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.server.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
    }
}

#[test]
fn only_chosen_registrable_domain_cookies_and_storage_leave_second_domain_absent() {
    // Domain extraction & PSL edge cases.
    assert_eq!(
        extract_registrable_domain("app.example.com").as_deref(),
        Some("example.com")
    );
    assert_eq!(
        extract_registrable_domain("a.b.example.co.uk").as_deref(),
        Some("example.co.uk")
    );
    assert_eq!(
        extract_registrable_domain("sub.tenant.github.io").as_deref(),
        Some("tenant.github.io")
    );
    assert!(extract_registrable_domain("co.uk").is_none());
    assert!(extract_registrable_domain("github.io").is_none());
    assert!(extract_registrable_domain("localhost").is_none());
    assert!(extract_registrable_domain("app.localhost").is_none());
    assert!(extract_registrable_domain("127.0.0.1").is_none());
    assert!(extract_registrable_domain("[::1]").is_none());
    assert!(host_matches_registrable_domain(
        "sub.example.com",
        "example.com"
    ));
    assert!(host_matches_registrable_domain(
        ".example.com",
        "example.com"
    ));
    assert!(!host_matches_registrable_domain(
        "evil-example.com",
        "example.com"
    ));
    assert!(!host_matches_registrable_domain(
        "other.example.org",
        "example.com"
    ));
    assert!(!host_matches_registrable_domain(
        "other.github.io",
        "tenant.github.io"
    ));

    // Filter a mixed jar containing cookies and localStorage from two distinct sites.
    let cookies = vec![
        make_cookie("sid", "example-session", Some(".example.com")),
        make_cookie("sub_tok", "sub-value", Some("app.example.com")),
        make_cookie("bank_sid", "bank-secret", Some(".secondbank.com")),
        make_cookie("lookalike", "evil", Some("evil-example.com")),
    ];
    let local_storage = vec![
        OriginLocalStorage {
            origin: "https://app.example.com".to_owned(),
            entries: BTreeMap::from([("auth".to_owned(), "tok-1".to_owned())]),
        },
        OriginLocalStorage {
            origin: "https://secondbank.com".to_owned(),
            entries: BTreeMap::from([("bank_token".to_owned(), "secret-2".to_owned())]),
        },
        OriginLocalStorage {
            origin: "https://evil-example.com".to_owned(),
            entries: BTreeMap::from([("x".to_owned(), "y".to_owned())]),
        },
    ];

    let payload = filter_exported_state_for_domain(
        "https://app.example.com/dashboard",
        "work",
        Some("tab-1".to_owned()),
        cookies,
        local_storage,
    )
    .expect("valid registrable domain");

    assert_eq!(payload.registrable_domain, "example.com");
    assert_eq!(payload.profile_id, "work");
    assert_eq!(payload.cookies.len(), 2);
    assert!(payload.cookies.iter().any(|c| c.name == "sid"));
    assert!(payload.cookies.iter().any(|c| c.name == "sub_tok"));
    assert!(!payload.cookies.iter().any(|c| c.name == "bank_sid"));
    assert!(!payload.cookies.iter().any(|c| c.name == "lookalike"));

    assert_eq!(payload.local_storage.len(), 1);
    assert_eq!(payload.local_storage[0].origin, "https://app.example.com");
    assert_eq!(
        payload.local_storage[0]
            .entries
            .get("auth")
            .map(String::as_str),
        Some("tok-1")
    );

    // Invalid / non-registrable URLs refused with LOGIN_HANDOFF_INVALID_DOMAIN.
    for bad_url in [
        "http://localhost:3000/app",
        "http://127.0.0.1:8080/",
        "https://[::1]/",
        "file:///etc/passwd",
        "about:blank",
        "https://user:pass@example.com/",
        "https://co.uk/",
    ] {
        let err = filter_exported_state_for_domain(bad_url, "default", None, vec![], vec![])
            .expect_err(bad_url);
        assert_eq!(err.code(), LOGIN_HANDOFF_INVALID_DOMAIN, "{bad_url}");
    }
}

#[test]
fn expired_60s_and_replayed_bundles_are_refused_with_typed_codes() {
    let sender = make_identity();
    let target = make_identity();
    let target_dev = make_device(&target, "Mac Studio");
    let sender_pub = sender.verifying_key().to_bytes();
    let payload = filter_exported_state_for_domain(
        "https://app.example.com/home",
        "default",
        Some("tab-9".to_owned()),
        vec![make_cookie("sid", "abc", Some(".example.com"))],
        vec![],
    )
    .expect("payload");

    let t0 = 1_760_000_000_i64;
    let bundle = seal_login_handoff_bundle(&sender, &target_dev, &payload, t0).expect("seal");
    assert_eq!(bundle.expires_at - bundle.issued_at, LOGIN_HANDOFF_TTL_SECS);
    assert_eq!(LOGIN_HANDOFF_TTL_SECS, 60);

    // Exactly at 60 s expiry -> LOGIN_HANDOFF_EXPIRED.
    let replay_expired = ReplayCache::new();
    let expired_err =
        open_login_handoff_bundle(&target, Some(sender_pub), &replay_expired, &bundle, t0 + 60)
            .expect_err("expired at +60s");
    assert_eq!(expired_err.code(), LOGIN_HANDOFF_EXPIRED);

    // Valid at +59 s -> succeeds ONCE.
    let replay = ReplayCache::new();
    let opened = open_login_handoff_bundle(&target, Some(sender_pub), &replay, &bundle, t0 + 59)
        .expect("valid before 60s");
    assert_eq!(opened.registrable_domain, "example.com");
    assert_eq!(opened.cookies.len(), 1);

    // Exact replay within lifetime -> LOGIN_HANDOFF_REPLAYED.
    let replayed_err =
        open_login_handoff_bundle(&target, Some(sender_pub), &replay, &bundle, t0 + 59)
            .expect_err("replay must be refused");
    assert_eq!(replayed_err.code(), LOGIN_HANDOFF_REPLAYED);
}

#[tokio::test]
async fn private_profile_is_refused_on_sender_and_target() {
    // 1. Sender filter refuses private profiles directly.
    for private_id in ["private", "Private", "private-1"] {
        let err = filter_exported_state_for_domain(
            "https://app.example.com/",
            private_id,
            None,
            vec![make_cookie("sid", "secret", Some(".example.com"))],
            vec![],
        )
        .expect_err(private_id);
        assert_eq!(err.code(), LOGIN_HANDOFF_PRIVATE_REFUSED, "{private_id}");
    }

    // 2. Sender service refuses private profile tab.
    let sender = NodeFixture::start("fx-lh-ps-", 2).await;
    let target = NodeFixture::start("fx-lh-pt-", 0).await;
    target.verifier.trust(&sender.identity);

    let sender_adapter = FakeBrowserAdapter::new(
        Some(ExportedSiteState {
            browser_id: "priv-tab".to_owned(),
            tab_id: None,
            profile_id: "private".to_owned(),
            url: "https://app.example.com/account".to_owned(),
            cookies: vec![make_cookie("sid", "priv-secret", Some(".example.com"))],
            local_storage: vec![],
        }),
        None,
    );
    sender
        .state
        .login_handoff()
        .set_browser_adapter(Arc::clone(&sender_adapter) as Arc<dyn LoginHandoffBrowserAdapter>);
    let transport = DirectHttpTransport::new(
        target.device("Mac Studio"),
        "Mac Studio",
        &target.base,
        &target.machine_control_token,
    );
    sender
        .state
        .login_handoff()
        .set_transport(Arc::clone(&transport) as Arc<dyn LoginHandoffTransport>);

    let err = sender
        .state
        .login_handoff()
        .send_login("priv-tab", "Mac Studio")
        .await
        .expect_err("sender must refuse private profile");
    assert_eq!(err.code(), LOGIN_HANDOFF_PRIVATE_REFUSED);
    assert!(
        transport.posted_bundles.lock().is_empty(),
        "no bundle may leave sender for a private profile"
    );

    // 3. Target refuses a forged bundle claiming a private profile even if validly signed!
    let target_adapter = FakeBrowserAdapter::new(None, None);
    target
        .state
        .login_handoff()
        .set_browser_adapter(Arc::clone(&target_adapter) as Arc<dyn LoginHandoffBrowserAdapter>);
    let forged_private_bundle = LoginHandoffBundle {
        version: LOGIN_HANDOFF_BUNDLE_VERSION,
        signer_device_id: sender.identity.device_id().to_string(),
        target_device_id: target.identity.device_id().to_string(),
        registrable_domain: "example.com".to_owned(),
        profile_id: "private".to_owned(),
        issued_at: target.clock.load(Ordering::SeqCst),
        expires_at: target.clock.load(Ordering::SeqCst) + LOGIN_HANDOFF_TTL_SECS,
        nonce_b64: BASE64.encode([42u8; 32]),
        sealed_b64: BASE64.encode(b"unused"),
        signature_b64: BASE64.encode([0u8; 64]),
    };
    let target_err = target
        .state
        .login_handoff()
        .receive_bundle(forged_private_bundle)
        .await
        .expect_err("target must refuse private profile");
    assert_eq!(target_err.code(), LOGIN_HANDOFF_PRIVATE_REFUSED);
    assert_eq!(target_adapter.import_calls(), 0);

    sender.shutdown().await;
    target.shutdown().await;
}

#[tokio::test]
async fn presence_required_on_sender_every_time_and_denied_aborts_export() {
    // Allow only 1 presence confirmation, then deny the 2nd send.
    let sender = NodeFixture::start("fx-lh-pr-", 1).await;
    let target = NodeFixture::start("fx-lh-prt-", 0).await;
    target.verifier.trust(&sender.identity);

    let sender_adapter = FakeBrowserAdapter::new(
        Some(ExportedSiteState {
            browser_id: "tab-1".to_owned(),
            tab_id: Some("shared-tab-1".to_owned()),
            profile_id: "default".to_owned(),
            url: "https://app.example.com/inbox".to_owned(),
            cookies: vec![make_cookie("sid", "s1", Some(".example.com"))],
            local_storage: vec![],
        }),
        None,
    );
    let target_adapter = FakeBrowserAdapter::new(None, None);
    sender
        .state
        .login_handoff()
        .set_browser_adapter(Arc::clone(&sender_adapter) as Arc<dyn LoginHandoffBrowserAdapter>);
    target
        .state
        .login_handoff()
        .set_browser_adapter(Arc::clone(&target_adapter) as Arc<dyn LoginHandoffBrowserAdapter>);
    let transport = DirectHttpTransport::new(
        target.device("Mac Studio"),
        "Mac Studio",
        &target.base,
        &target.machine_control_token,
    );
    sender
        .state
        .login_handoff()
        .set_transport(Arc::clone(&transport) as Arc<dyn LoginHandoffTransport>);

    // 1st send: presence succeeds (call #1), export runs (call #1), target imports (call #1).
    let res = sender
        .state
        .login_handoff()
        .send_login("tab-1", "Mac Studio")
        .await
        .expect("first send succeeds");
    assert_eq!(res.outcome, LoginHandoffOutcome::Works);
    assert_eq!(sender.presence.calls(), 1);
    assert_eq!(sender_adapter.export_calls(), 1);
    assert_eq!(target_adapter.import_calls(), 1);

    // 2nd send: presence MUST be requested again (not cached!), and because it is denied,
    // export MUST be aborted (export_calls stays 1, import_calls stays 1).
    let denied = sender
        .state
        .login_handoff()
        .send_login("tab-1", "Mac Studio")
        .await
        .expect_err("second send must fail when presence denied");
    assert_eq!(denied.code(), LOGIN_HANDOFF_PRESENCE_DENIED);
    assert_eq!(
        sender.presence.calls(),
        2,
        "presence must be asked every time"
    );
    assert_eq!(
        sender_adapter.export_calls(),
        1,
        "denied presence must abort before export_tab_state"
    );
    assert_eq!(
        target_adapter.import_calls(),
        1,
        "denied presence must never deliver a bundle"
    );

    sender.shutdown().await;
    target.shutdown().await;
}

#[tokio::test]
async fn nothing_written_to_disk_on_sender_or_target_during_handoff() {
    let sender = NodeFixture::start("fx-lh-ds-", 1).await;
    let target = NodeFixture::start("fx-lh-dt-", 0).await;
    target.verifier.trust(&sender.identity);

    let cookie_secret = "SENTINEL_COOKIE_SECRET_NEVER_ON_DISK_9911";
    let storage_secret = "SENTINEL_STORAGE_SECRET_NEVER_ON_DISK_8822";
    let sender_adapter = FakeBrowserAdapter::new(
        Some(ExportedSiteState {
            browser_id: "tab-mem".to_owned(),
            tab_id: Some("shared-mem".to_owned()),
            profile_id: "work".to_owned(),
            url: "https://app.example.com/settings".to_owned(),
            cookies: vec![
                make_cookie("auth_cookie", cookie_secret, Some(".example.com")),
                make_cookie("other_site", "DO_NOT_SEND", Some(".other.org")),
            ],
            local_storage: vec![OriginLocalStorage {
                origin: "https://app.example.com".to_owned(),
                entries: BTreeMap::from([("jwt".to_owned(), storage_secret.to_owned())]),
            }],
        }),
        Some(ReloadInspection {
            initial_url: "https://app.example.com/settings".to_owned(),
            final_url: "https://app.example.com/settings".to_owned(),
            status_code: Some(200),
            has_password_field_after_reload: false,
        }),
    );
    let target_adapter = FakeBrowserAdapter::new(None, None);
    sender
        .state
        .login_handoff()
        .set_browser_adapter(Arc::clone(&sender_adapter) as Arc<dyn LoginHandoffBrowserAdapter>);
    target
        .state
        .login_handoff()
        .set_browser_adapter(Arc::clone(&target_adapter) as Arc<dyn LoginHandoffBrowserAdapter>);
    let transport = DirectHttpTransport::new(
        target.device("Mac Studio"),
        "Mac Studio",
        &target.base,
        &target.machine_control_token,
    );
    sender.state.login_handoff().set_transport(transport);

    // Snapshot every file + content hash in both sender and target roots BEFORE handoff.
    let sender_before = snapshot_tree(sender.dir.path());
    let target_before = snapshot_tree(target.dir.path());

    let result = sender
        .state
        .login_handoff()
        .send_login("tab-mem", "Mac Studio")
        .await
        .expect("memory-only handoff succeeds");
    assert_eq!(result.outcome, LoginHandoffOutcome::Works);
    assert_eq!(result.profile_id, "work");
    assert_eq!(result.registrable_domain, "example.com");

    // Verify target received ONLY example.com cookies and storage in memory.
    let imported = target_adapter.take_imported();
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0].profile_id, "work");
    assert_eq!(imported[0].cookies.len(), 1);
    assert_eq!(imported[0].cookies[0].value, cookie_secret);
    assert_eq!(imported[0].local_storage.len(), 1);
    assert_eq!(
        imported[0].local_storage[0]
            .entries
            .get("jwt")
            .map(String::as_str),
        Some(storage_secret)
    );

    // Snapshot AFTER handoff: zero new, removed, or modified files on either machine!
    let sender_after = snapshot_tree(sender.dir.path());
    let target_after = snapshot_tree(target.dir.path());
    assert_eq!(
        sender_before, sender_after,
        "sender must not write or modify any file on disk during login handoff"
    );
    assert_eq!(
        target_before, target_after,
        "target must not write or modify any file on disk during login handoff"
    );
    assert!(!tree_contains_bytes(
        sender.dir.path(),
        cookie_secret.as_bytes()
    ));
    assert!(!tree_contains_bytes(
        target.dir.path(),
        cookie_secret.as_bytes()
    ));
    assert!(!tree_contains_bytes(
        target.dir.path(),
        storage_secret.as_bytes()
    ));

    sender.shutdown().await;
    target.shutdown().await;
}

#[test]
fn sealed_and_signed_bundle_rejects_wrong_target_self_signed_revoked_signer_and_tampered_domain() {
    let alice = make_identity();
    let bob = make_identity();
    let carol = make_identity();
    let bob_dev = make_device(&bob, "Bob");
    let alice_pub = alice.verifying_key().to_bytes();
    let now = 1_760_000_000_i64;

    let payload = filter_exported_state_for_domain(
        "https://app.example.com/home",
        "default",
        None,
        vec![make_cookie("sid", "v1", Some(".example.com"))],
        vec![],
    )
    .expect("payload");

    let bundle = seal_login_handoff_bundle(&alice, &bob_dev, &payload, now).expect("seal");

    // 1. Wrong target (Carol tries to open bundle addressed to Bob).
    let err = open_login_handoff_bundle(&carol, Some(alice_pub), &ReplayCache::new(), &bundle, now)
        .expect_err("wrong target");
    assert_eq!(err.code(), LOGIN_HANDOFF_WRONG_TARGET);

    // 2. Self-signed bundle refused on both seal and open.
    let alice_dev = make_device(&alice, "Alice");
    let seal_self_err = seal_login_handoff_bundle(&alice, &alice_dev, &payload, now)
        .expect_err("cannot seal to self");
    assert_eq!(seal_self_err.code(), LOGIN_HANDOFF_SELF_SIGNED);

    let mut self_bundle = bundle.clone();
    self_bundle.signer_device_id = bob.device_id().to_string();
    let open_self_err = open_login_handoff_bundle(
        &bob,
        Some(bob.verifying_key().to_bytes()),
        &ReplayCache::new(),
        &self_bundle,
        now,
    )
    .expect_err("self-signed refused");
    assert_eq!(open_self_err.code(), LOGIN_HANDOFF_SELF_SIGNED);

    // 3. Revoked / unknown signer refused (verifier returns None).
    let revoked_err = open_login_handoff_bundle(&bob, None, &ReplayCache::new(), &bundle, now)
        .expect_err("revoked signer refused");
    assert_eq!(revoked_err.code(), LOGIN_HANDOFF_UNTRUSTED_SIGNER);

    // 4. Tampered outer domain breaks signature.
    let mut tampered_outer = bundle.clone();
    tampered_outer.registrable_domain = "other.org".to_owned();
    let bad_sig_err = open_login_handoff_bundle(
        &bob,
        Some(alice_pub),
        &ReplayCache::new(),
        &tampered_outer,
        now,
    )
    .expect_err("tampered domain must fail signature");
    assert_eq!(bad_sig_err.code(), LOGIN_HANDOFF_BAD_SIGNATURE);

    // 5. Compromised sender signs a bundle whose decrypted payload smuggles a second domain's cookie!
    let smuggled = LoginHandoffPayload {
        registrable_domain: "example.com".to_owned(),
        profile_id: "default".to_owned(),
        tab_url: "https://app.example.com/home".to_owned(),
        tab_id: None,
        cookies: vec![
            make_cookie("sid", "ok", Some(".example.com")),
            make_cookie("stolen", "bad", Some(".victim-bank.com")),
        ],
        local_storage: vec![],
    };
    // Direct validation rejects smuggling before sealing AND after decryption.
    let validate_err = validate_decrypted_payload("example.com", "default", &smuggled)
        .expect_err("smuggled second domain cookie must be rejected");
    assert_eq!(validate_err.code(), LOGIN_HANDOFF_DOMAIN_MISMATCH);

    // Also prove target rejects a hand-crafted signed ciphertext containing a second domain!
    let nonce = [7u8; 32];
    let json_bytes = serde_json::to_vec(&smuggled).expect("json");
    let mut framed = Vec::new();
    framed.extend_from_slice(LOGIN_HANDOFF_DOMAIN);
    framed.extend_from_slice(bob.device_id().to_string().as_bytes());
    framed.push(0);
    framed.extend_from_slice(&nonce);
    framed.extend_from_slice(&json_bytes);
    let sealed = keyferryx_core::crypto::encrypt(&framed, &[bob.recipient()]).expect("encrypt");
    // Build canonical signature preimage matching seal_login_handoff_bundle.
    let mut preimage = Vec::new();
    preimage.extend_from_slice(LOGIN_HANDOFF_DOMAIN);
    preimage.extend_from_slice(b"signature\0");
    preimage.push(LOGIN_HANDOFF_BUNDLE_VERSION);
    for part in [
        alice.device_id().to_string(),
        bob.device_id().to_string(),
        "example.com".to_owned(),
        "default".to_owned(),
    ] {
        preimage.extend_from_slice(&(part.len() as u32).to_be_bytes());
        preimage.extend_from_slice(part.as_bytes());
    }
    preimage.extend_from_slice(&now.to_be_bytes());
    preimage.extend_from_slice(&(now + LOGIN_HANDOFF_TTL_SECS).to_be_bytes());
    preimage.extend_from_slice(&nonce);
    preimage.extend_from_slice(&Sha256::digest(&sealed));
    let sig = alice.sign(&preimage);
    let smuggled_bundle = LoginHandoffBundle {
        version: LOGIN_HANDOFF_BUNDLE_VERSION,
        signer_device_id: alice.device_id().to_string(),
        target_device_id: bob.device_id().to_string(),
        registrable_domain: "example.com".to_owned(),
        profile_id: "default".to_owned(),
        issued_at: now,
        expires_at: now + LOGIN_HANDOFF_TTL_SECS,
        nonce_b64: BASE64.encode(nonce),
        sealed_b64: BASE64.encode(&sealed),
        signature_b64: BASE64.encode(sig.to_bytes()),
    };
    let smuggled_err = open_login_handoff_bundle(
        &bob,
        Some(alice_pub),
        &ReplayCache::new(),
        &smuggled_bundle,
        now,
    )
    .expect_err("target must reject decrypted payload with second domain");
    assert_eq!(smuggled_err.code(), LOGIN_HANDOFF_DOMAIN_MISMATCH);
}

#[test]
fn reload_classifier_returns_works_refused_and_unknown_and_offers_live_view_and_vault_on_refused() {
    // 1. 200 OK staying on non-auth URL within same registrable domain -> Works.
    let works = classify_reload_outcome(&ReloadInspection {
        initial_url: "https://app.example.com/dashboard".to_owned(),
        final_url: "https://app.example.com/dashboard".to_owned(),
        status_code: Some(200),
        has_password_field_after_reload: false,
    });
    assert_eq!(works, LoginHandoffOutcome::Works);
    let works_result = LoginHandoffResult::from_outcome(
        works,
        "example.com".to_owned(),
        "default".to_owned(),
        Some("tab-1".to_owned()),
        Some("b-1".to_owned()),
    );
    assert!(!works_result.offer_live_view);
    assert!(!works_result.offer_vault_sign_in);

    // 2. HTTP 401 -> Refused (offers both live view & vault sign-in).
    let refused_401 = classify_reload_outcome(&ReloadInspection {
        initial_url: "https://app.example.com/dashboard".to_owned(),
        final_url: "https://app.example.com/dashboard".to_owned(),
        status_code: Some(401),
        has_password_field_after_reload: false,
    });
    assert_eq!(refused_401, LoginHandoffOutcome::Refused);

    // 3. HTTP 403 -> Refused.
    assert_eq!(
        classify_reload_outcome(&ReloadInspection {
            initial_url: "https://app.example.com/dashboard".to_owned(),
            final_url: "https://app.example.com/dashboard".to_owned(),
            status_code: Some(403),
            has_password_field_after_reload: false,
        }),
        LoginHandoffOutcome::Refused
    );

    // 4. Redirect to /login -> Refused, and LoginHandoffResult offers live view AND vault sign-in.
    let refused_redirect = classify_reload_outcome(&ReloadInspection {
        initial_url: "https://app.example.com/dashboard".to_owned(),
        final_url: "https://auth.example.com/login?next=/dashboard".to_owned(),
        status_code: Some(200),
        has_password_field_after_reload: true,
    });
    assert_eq!(refused_redirect, LoginHandoffOutcome::Refused);
    let refused_result = LoginHandoffResult::from_outcome(
        refused_redirect,
        "example.com".to_owned(),
        "default".to_owned(),
        Some("tab-1".to_owned()),
        Some("b-1".to_owned()),
    );
    assert!(refused_result.offer_live_view);
    assert!(refused_result.offer_vault_sign_in);

    // 5. Missing status code without explicit auth redirect -> Unknown.
    let unknown = classify_reload_outcome(&ReloadInspection {
        initial_url: "https://app.example.com/dashboard".to_owned(),
        final_url: "https://app.example.com/dashboard".to_owned(),
        status_code: None,
        has_password_field_after_reload: false,
    });
    assert_eq!(unknown, LoginHandoffOutcome::Unknown);
    let unknown_result = LoginHandoffResult::from_outcome(
        unknown,
        "example.com".to_owned(),
        "default".to_owned(),
        None,
        None,
    );
    assert!(!unknown_result.offer_live_view);
    assert!(!unknown_result.offer_vault_sign_in);
}

#[tokio::test]
async fn route_rejects_non_control_and_phone_devices_with_403() {
    let target = NodeFixture::start("fx-lh-rt-", 0).await;
    let sender = make_identity();
    target.verifier.trust(&sender);
    let target_adapter = FakeBrowserAdapter::new(None, None);
    target
        .state
        .login_handoff()
        .set_browser_adapter(Arc::clone(&target_adapter) as Arc<dyn LoginHandoffBrowserAdapter>);

    let payload = filter_exported_state_for_domain(
        "https://app.example.com/home",
        "default",
        None,
        vec![make_cookie("sid", "v1", Some(".example.com"))],
        vec![],
    )
    .expect("payload");
    let bundle = seal_login_handoff_bundle(
        &sender,
        &target.device("Target"),
        &payload,
        target.clock.load(Ordering::SeqCst),
    )
    .expect("seal");
    let body = serde_json::to_vec(&bundle).expect("json");
    let url = format!("{}{LOGIN_HANDOFF_ROUTE}", target.base);

    // 1. Machine + View-only cannot even be issued by auth invariants, and a View-only device
    //    (Mirror + View) gets 403 LOGIN_HANDOFF_FORBIDDEN_TRANSPORT.
    assert!(
        target
            .state
            .auth_manager
            .issue_test_grant(DevicePermission::View, DeviceAccessScope::Machine)
            .is_err(),
        "Machine scope requires Control permission"
    );
    let view_pin = target
        .state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::View);
    let (view_token, _) = target
        .state
        .auth_manager
        .exchange_pairing_code(&view_pin, "mirror-viewer")
        .expect("exchange view");

    let view_resp = target
        .http
        .post(&url)
        .bearer_auth(&view_token)
        .header("content-type", "application/json")
        .body(body.clone())
        .send()
        .await
        .expect("post view");
    assert_eq!(view_resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        view_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let view_err: ErrorEnvelope =
        serde_json::from_slice(&view_resp.bytes().await.expect("bytes")).expect("error envelope");
    assert_eq!(view_err.error.code, LOGIN_HANDOFF_FORBIDDEN_TRANSPORT);

    // 2. Phone / Mirror + Control device -> 403 LOGIN_HANDOFF_FORBIDDEN_TRANSPORT.
    let phone_pin = target
        .state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (phone_token, _) = target
        .state
        .auth_manager
        .exchange_pairing_code(&phone_pin, "iphone")
        .expect("exchange phone");

    let phone_resp = target
        .http
        .post(&url)
        .bearer_auth(&phone_token)
        .header("content-type", "application/json")
        .body(body.clone())
        .send()
        .await
        .expect("post phone");
    assert_eq!(phone_resp.status(), reqwest::StatusCode::FORBIDDEN);
    let phone_err: ErrorEnvelope =
        serde_json::from_slice(&phone_resp.bytes().await.expect("bytes")).expect("error envelope");
    assert_eq!(phone_err.error.code, LOGIN_HANDOFF_FORBIDDEN_TRANSPORT);

    // Neither forbidden request consumed the bundle or imported anything.
    assert_eq!(target_adapter.import_calls(), 0);

    // 3. Machine + Control device succeeds with 200 OK + Cache-Control: no-store.
    let ok_resp = target
        .http
        .post(&url)
        .bearer_auth(&target.machine_control_token)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("post machine control");
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        ok_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let result: LoginHandoffResult =
        serde_json::from_slice(&ok_resp.bytes().await.expect("bytes")).expect("result");
    assert_eq!(result.outcome, LoginHandoffOutcome::Works);
    assert_eq!(target_adapter.import_calls(), 1);

    // 4. After revoking signer in the vault verifier, a fresh bundle from that signer is refused with 403.
    target.verifier.revoke(&sender);
    let fresh_bundle = seal_login_handoff_bundle(
        &sender,
        &target.device("Target"),
        &payload,
        target.clock.load(Ordering::SeqCst),
    )
    .expect("seal fresh");
    let revoked_resp = target
        .http
        .post(&url)
        .bearer_auth(&target.machine_control_token)
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&fresh_bundle).expect("json"))
        .send()
        .await
        .expect("post revoked");
    assert_eq!(revoked_resp.status(), reqwest::StatusCode::FORBIDDEN);
    let revoked_err: ErrorEnvelope =
        serde_json::from_slice(&revoked_resp.bytes().await.expect("bytes")).expect("error");
    assert_eq!(revoked_err.error.code, LOGIN_HANDOFF_UNTRUSTED_SIGNER);
    assert_eq!(target_adapter.import_calls(), 1);

    target.shutdown().await;
}

#[test]
fn cli_parses_browser_login_send_browser_id_and_to_host() {
    assert_eq!(
        parse_browser_login_cli([
            "ferryx-cli",
            "browser",
            "login",
            "send",
            "--browser-id",
            "tab-42",
            "--to",
            "Mac Studio",
        ]),
        Some(Ok(BrowserLoginCliCommand::Send {
            browser_id: "tab-42".to_owned(),
            target_host: "Mac Studio".to_owned(),
            json: false,
        }))
    );

    assert_eq!(
        parse_browser_login_cli([
            "ferryx-cli",
            "browser",
            "login",
            "send",
            "--browser-id=tab-99",
            "--to=omarchy",
            "--json",
        ]),
        Some(Ok(BrowserLoginCliCommand::Send {
            browser_id: "tab-99".to_owned(),
            target_host: "omarchy".to_owned(),
            json: true,
        }))
    );

    // Non-login browser subcommands return None so dispatch continues.
    assert!(parse_browser_login_cli(["ferryx-cli", "browser", "list"]).is_none());
    assert!(parse_browser_login_cli(["ferryx-cli", "browser", "sync", "status"]).is_none());

    // Missing required flags or unknown subcommands return Err.
    assert!(parse_browser_login_cli(["ferryx-cli", "browser", "login"])
        .unwrap()
        .is_err());
    assert!(parse_browser_login_cli([
        "ferryx-cli",
        "browser",
        "login",
        "send",
        "--browser-id",
        "t1"
    ])
    .unwrap()
    .is_err());
    assert!(
        parse_browser_login_cli(["ferryx-cli", "browser", "login", "send", "--to", "omarchy"])
            .unwrap()
            .is_err()
    );
}

#[test]
fn local_storage_import_script_guards_live_origin_in_js() {
    use crate::browser::login_handoff::{build_local_storage_import_script, OriginLocalStorage};

    let mut entries = BTreeMap::new();
    entries.insert("session_token".to_owned(), "tok-123".to_owned());
    let origins = vec![OriginLocalStorage {
        origin: "https://app.example.com".to_owned(),
        entries,
    }];

    let script = build_local_storage_import_script(&origins, "https://app.example.com/dashboard")
        .expect("matching origin emits script");
    assert!(
        script.contains(r#"if (window.location.origin !== "https://app.example.com") return false;"#),
        "script must guard window.location.origin atomically before localStorage.setItem: {script:?}"
    );
    assert!(script.contains("localStorage.setItem"));
    assert!(
        build_local_storage_import_script(&origins, "https://evil.example.com/login").is_none(),
        "foreign origin must produce no import script"
    );
}
