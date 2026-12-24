//! Native pairing orchestration. Only the daemon constructs this authority.
#[cfg(test)]
mod native_transport_tests {
    use super::*;
    #[tokio::test]
    async fn redirect_never_forwards_credential_and_failed_migration_preserves_source() {
        let root = tempfile::tempdir().unwrap();
        let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let destination = format!("http://{}/stolen", sink.local_addr().unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let router = axum::Router::new().route(
            "/host/a/api/v1/capabilities",
            axum::routing::get(move |headers: axum::http::HeaderMap| async move {
                assert_eq!(
                    headers.get("authorization").unwrap(),
                    "Bearer private-fixture-secret"
                );
                axum::response::Redirect::temporary(&destination)
            }),
        );
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, router).await });
        // Subscribe before the migration; sink accepts are checked without timing windows.
        tasks.spawn(async move {
            let accepted = sink.accept().await;
            let _ = seen_tx.send(());
            accepted.map(|_| ())
        });
        let service = PairedHostService::open_test_loopback(root.path().join("data"));
        let source = root.path().join("legacy");
        std::fs::write(&source, b"private-fixture-secret").unwrap();
        let outcome = service
            .migrate_legacy(MigrationRequest {
                relay_origin: origin,
                machine_id: "a".into(),
                display_label: "a".into(),
                device_token: Secret("private-fixture-secret".into()),
            })
            .await;
        tasks.shutdown().await;
        assert_eq!(outcome.unwrap_err().code, "PAIRED_HOST_MIGRATION_PENDING");
        assert!(seen_rx.await.is_err(), "redirect was followed");
        assert_eq!(std::fs::read(&source).unwrap(), b"private-fixture-secret");
        assert!(service.list().await.unwrap().is_empty());
        let receipt = root.path().to_owned();
        root.close().unwrap();
        eprintln!("A13 redirect_rejected=true no_token_forwarding=true migration_source_retained=true cleanup={}", !receipt.exists());
    }
    #[tokio::test]
    async fn paused_authenticated_response_cannot_adopt_after_repair_or_forget() {
        use axum::{
            routing::{get, post},
            Json,
        };
        use serde_json::json;
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        // Each delayed HTTP request publishes its release gate before awaiting it.
        let (arrived, mut arrivals) =
            tokio::sync::mpsc::channel::<tokio::sync::oneshot::Sender<()>>(2);
        let router = axum::Router::new()
            .route("/api/v1/pair/exchange", post(|Json(input): Json<serde_json::Value>| async move {
                // The real direct gateway deserializes `PairExchangeRequest`, whose field is
                // `code`; a fixture that reads `pin` let a mismatch in the client ship.
                let pin = input["code"].as_str().expect("direct gateway requires code");
                Json(json!({"token": pin, "machineId": if pin == "other" { "b" } else { "a" },
                    "device": {"id":"fixture", "name":"fixture", "permission":"control", "accessScope":"machine", "createdAt":1, "lastSeenAt":1}}))
            }))
            .route("/host/{machine}/api/v1/capabilities", get(move |axum::extract::Path(machine): axum::extract::Path<String>, headers: axum::http::HeaderMap| {
                let arrived = arrived.clone();
                async move {
                    let authorization = headers.get("authorization").unwrap().to_str().unwrap();
                    assert!(authorization.starts_with("Bearer "));
                    if authorization == "Bearer delayed" {
                        let (release, gate) = tokio::sync::oneshot::channel();
                        arrived.send(release).await.unwrap();
                        tokio::time::timeout(Duration::from_secs(5), gate).await.unwrap().unwrap();
                    }
                    Json(json!({"apiVersion":1,"machineId":machine,"daemonEpoch":"1","platform":"macos","accessScope":"machine","permission":"control","capabilities":[],"limits":{"directoryEntries":10,"terminalSessions":10}}))
                }
            }));
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, router).await });
        let service = PairedHostService::open_test_loopback(root.path().join("data"));
        let pair = |pin: &str| PairRequest {
            relay_origin: origin.clone(),
            pin: Secret(pin.into()),
            display_label: "fixture".into(),
        };
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            let other = service.pair(pair("other")).await.unwrap();
            let initial = service.pair(pair("initial")).await.unwrap();
            for forget in [false, true] {
                let pending = service.pair(pair("delayed"));
                let mutation = async {
                    let release = arrivals.recv().await.unwrap();
                    let replacement = service.pair(pair("replacement")).await.unwrap();
                    if forget {
                        service
                            .forget(replacement.host_id.clone(), replacement.generation)
                            .await
                            .unwrap();
                    }
                    release.send(()).unwrap();
                    replacement
                };
                let (pending, replacement) = tokio::join!(pending, mutation);
                assert_eq!(pending.unwrap_err().code, "PAIRED_HOST_STALE_GENERATION");
                assert_eq!(
                    service
                        .read(MigrationReceipt {
                            host_id: other.host_id.clone(),
                            generation: other.generation
                        })
                        .await
                        .unwrap(),
                    other
                );
                let rows = service.list().await.unwrap();
                if forget {
                    assert_eq!(rows, vec![other.clone()]);
                } else {
                    assert!(rows.contains(&replacement));
                    assert_eq!(replacement.generation.0, initial.generation.0 + 1);
                }
            }
        })
        .await;
        tasks.shutdown().await;
        let refused = tokio::net::TcpStream::connect(address).await.is_err();
        let path = root.path().to_owned();
        root.close().unwrap();
        eprintln!("A13 paused_authenticated_http=true subscribed_gate=true stale_repair_rejected=true forgotten_tombstone_rejected=true other_host_preserved=true listener_refused={refused} root_removed={}", !path.exists());
        assert!(refused);
        result.unwrap();
    }
    #[test]
    fn secret_debug_and_production_origin_policy() {
        let request = PairRequest {
            relay_origin: "https://relay.example".into(),
            pin: Secret("secret-pin".into()),
            display_label: "host".into(),
        };
        assert!(!format!(
            "{:?}",
            crate::daemon::protocol::DaemonRequest::PairedHostPair { request }
        )
        .contains("secret-pin"));
        for origin in [
            "http://127.0.0.1:1234",
            "http://public.example",
            "https://user@relay.example",
            "https://relay.example/?token=secret",
            "https://relay.example/host/a",
        ] {
            assert!(inventory::normalize_origin(origin).is_err());
        }
    }

    #[test]
    fn r5_n1_multibyte_error_message_truncates_on_char_boundary() {
        let message: String = "あ".repeat(200);
        let body = format!(r#"{{"message":"{message}"}}"#);
        let error = map_http_error(reqwest::StatusCode::BAD_REQUEST, body.as_bytes());
        assert_eq!(error.message.chars().count(), 170);
        assert_eq!(error.message.len(), 510);
    }

    #[test]
    fn r5_n1_mixed_boundary_message_stays_valid_utf8() {
        let ascii: String = "a".repeat(170);
        let multibyte: String = "あ".repeat(171);
        let body = format!(r#"{{"message":"{ascii}{multibyte}"}}"#);
        let error = map_http_error(reqwest::StatusCode::BAD_REQUEST, body.as_bytes());
        assert!(error.message.ends_with('あ'));
    }

    #[test]
    fn r5_n2_error_details_projection_is_allowlisted_and_sanitized() {
        let body = r#"{"code":"UNAUTHORIZED","message":"denied","details":{"hint":"check relay","deviceToken":"0123456789abcdef0123456789abcdef"},"request_id":"req-1","machine_id":"m","nested":{"token":"t"}}"#;
        let error = map_http_error(reqwest::StatusCode::UNAUTHORIZED, body.as_bytes());
        assert_eq!(error.code, "UNAUTHORIZED");
        let details = error.details.expect("safe details retained");
        assert_eq!(
            details.get("hint").and_then(|v| v.as_str()),
            Some("check relay")
        );
        assert_eq!(
            details.get("request_id").and_then(|v| v.as_str()),
            Some("req-1")
        );
        assert!(details.get("deviceToken").is_none());
        assert!(details.get("machine_id").is_none());
        assert!(details.get("nested").is_none());
        assert!(!serde_json::to_string(&details)
            .unwrap()
            .contains("0123456789abcdef"));
    }

    /// Direct pairing posts to the machine's own gateway, whose `PairExchangeRequest`
    /// deserializes `code`. Sending only `pin` (which the relay accepts) made every direct
    /// pairing fail with a 422 that surfaced as a generic invalid-input refusal.
    #[tokio::test]
    async fn direct_pairing_posts_the_code_field_the_gateway_deserializes() {
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<serde_json::Value>();
        let seen_tx = Arc::new(std::sync::Mutex::new(Some(seen_tx)));
        let router = axum::Router::new().route(
            "/api/v1/pair/exchange",
            axum::routing::post(move |axum::Json(input): axum::Json<serde_json::Value>| {
                let seen_tx = Arc::clone(&seen_tx);
                async move {
                    // Mirror the real handler: the body must deserialize a `code` string.
                    let code = input["code"]
                        .as_str()
                        .expect("direct gateway requires `code`")
                        .to_owned();
                    let _ = seen_tx
                        .lock()
                        .unwrap()
                        .take()
                        .map(|tx| tx.send(input.clone()));
                    axum::Json(serde_json::json!({
                        "token": "issued-token",
                        "machineId": "machine-direct",
                        "code": code,
                        "device": {
                            "id": "device-direct",
                            "name": "Ferryx Desktop",
                            "permission": "control",
                            "accessScope": "machine",
                            "createdAt": 1,
                            "lastSeenAt": 1,
                        },
                    }))
                }
            }),
        );
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, router).await });
        let service = PairedHostService::open_test_loopback(root.path().join("data"));
        // Reachability/capability probes are not what this test asserts, so let them 404 and
        // only require that the exchange itself carried `code`.
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            service.pair(PairRequest {
                relay_origin: origin,
                pin: Secret("abc123".into()),
                display_label: "direct".into(),
            }),
        )
        .await;
        let body = seen_rx.await.expect("the gateway saw a pair exchange");
        tasks.abort_all();
        assert_eq!(body["code"].as_str(), Some("abc123"));
        assert_eq!(body["pin"].as_str(), Some("abc123"));
    }
}

use super::direct_connect::stop_direct;
use super::direct_route::GLOBAL_DIRECT_ROUTES;
use super::inventory::{
    self, ExternalChange, GrantScope, HostView, Inventory, InventoryError, LegacyCredential,
    MigrationReceipt, Pairing,
};
use super::reachability::{
    now_ms, HostReachability, ReachabilityBook, ReachabilitySink, ReachabilityState,
};
use crate::scoped_contracts::Epoch;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PairRequest {
    pub relay_origin: String,
    pub pin: Secret,
    pub display_label: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MigrationRequest {
    pub relay_origin: String,
    pub machine_id: String,
    pub display_label: String,
    pub device_token: Secret,
}
/// Redeems an account grant end-to-end encrypted: the relay only allocates the opaque
/// session (with the account session token) and never sees the exchange or the token.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RedeemGrantRequest {
    pub relay_origin: String,
    pub machine_id: String,
    pub display_label: String,
    pub pairing_token: Secret,
    pub machine_attach_public_key: String,
    pub enrollment_epoch: String,
    pub account_session_token: Secret,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}
impl ServiceError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
            retryable: None,
        }
    }
    pub fn with_details(mut self, details: Option<serde_json::Value>) -> Self {
        self.details = details.map(Box::new);
        self
    }
    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }
    pub fn unavailable() -> Self {
        InventoryError::Unavailable.into()
    }
    fn invalid() -> Self {
        InventoryError::InvalidInput.into()
    }
    fn migration() -> Self {
        InventoryError::MigrationPending.into()
    }
}
impl From<InventoryError> for ServiceError {
    fn from(error: InventoryError) -> Self {
        let (code, retryable) = match error {
            InventoryError::InvalidInput => ("PAIRED_HOST_INVALID_INPUT", false),
            InventoryError::StaleGeneration => ("PAIRED_HOST_STALE_GENERATION", true),
            InventoryError::Unauthorized => ("PAIRED_HOST_UNAUTHORIZED", false),
            InventoryError::MigrationPending => ("PAIRED_HOST_MIGRATION_PENDING", false),
            InventoryError::InsecureRelay => ("PAIRED_HOST_INSECURE_RELAY", false),
            _ => ("PAIRED_HOST_UNAVAILABLE", true),
        };
        Self {
            code: code.into(),
            message: error.to_string(),
            details: None,
            retryable: Some(retryable),
        }
    }
}
pub type Result<T> = std::result::Result<T, ServiceError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InventoryChangeEvent {
    pub r#type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<HostView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

pub type InventoryEventSink = Arc<dyn Fn(InventoryChangeEvent) + Send + Sync>;

use super::platform_view::{HostPlatformView, PlatformBook, PlatformSink};
use crate::remote::machine_protocol::Platform;

struct Owner {
    directory: PathBuf,
    inventory: Option<std::result::Result<Inventory, InventoryError>>,
    #[cfg(test)]
    loopback_http: bool,
}
#[cfg(test)]
type VerificationGate = Arc<
    Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
>;

#[derive(Clone)]
pub struct PairedHostService {
    inventory: Arc<Mutex<Owner>>,
    pub(crate) http: reqwest::Client,
    pub(crate) event_sink: Option<InventoryEventSink>,
    pub(crate) reachability: Arc<Mutex<ReachabilityBook>>,
    pub(crate) reachability_sink: Option<ReachabilitySink>,
    pub(crate) platform: Arc<Mutex<PlatformBook>>,
    platform_sink: Arc<Mutex<Option<PlatformSink>>>,
    authority_changes: tokio::sync::watch::Sender<(u64, String)>,
    pub(crate) reconcile_state: super::account_reconcile::ReconcileState,
    #[cfg(test)]
    verification_gate: VerificationGate,
    #[cfg(test)]
    loopback_http: bool,
}
impl PairedHostService {
    pub fn open(directory: PathBuf) -> Self {
        // Loading is deferred to the first off-thread gated operation. Constructing
        // the synchronous daemon never joins a disk worker on an executor thread.
        Self {
            inventory: Arc::new(Mutex::new(Owner {
                directory,
                inventory: None,
                #[cfg(test)]
                loopback_http: false,
            })),
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(12))
                .build()
                .expect("native HTTP client"),
            event_sink: None,
            reachability: Arc::new(Mutex::new(ReachabilityBook::default())),
            reachability_sink: None,
            platform: Arc::new(Mutex::new(PlatformBook::default())),
            platform_sink: Arc::new(Mutex::new(None)),
            authority_changes: tokio::sync::watch::channel((0, String::new())).0,
            reconcile_state: super::account_reconcile::ReconcileState::default(),
            #[cfg(test)]
            verification_gate: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            loopback_http: false,
        }
    }
    pub fn set_event_sink(&mut self, sink: InventoryEventSink) {
        self.event_sink = Some(sink);
    }
    pub fn set_platform_sink(&self, sink: PlatformSink) {
        *self
            .platform_sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sink);
    }

    pub async fn record_platform(
        &self,
        host_id: String,
        generation: Epoch,
        platform: Platform,
    ) -> bool {
        self.update_platform(host_id, generation, platform, false)
            .await
    }

    pub async fn seed_platform_if_absent(
        &self,
        host_id: String,
        generation: Epoch,
        platform: Platform,
    ) -> bool {
        self.update_platform(host_id, generation, platform, true)
            .await
    }

    async fn update_platform(
        &self,
        host_id: String,
        generation: Epoch,
        platform: Platform,
        seed: bool,
    ) -> bool {
        let book = Arc::clone(&self.platform);
        let sink = Arc::clone(&self.platform_sink);
        self.run(move |store| {
            store.read_verified(&host_id, generation)?;
            let mut book = book.lock().map_err(|_| InventoryError::Unavailable)?;
            // A repeated observation refreshes the timestamp but does not emit another event.
            let changed = book
                .get(&host_id, generation)
                .is_none_or(|entry| entry.platform != platform);
            let updated_at_ms = book
                .get(&host_id, generation)
                .map_or_else(now_ms, |current| current.updated_at_ms.max(now_ms()));
            let entry = HostPlatformView {
                host_id,
                generation,
                platform,
                updated_at_ms,
            };
            let inserted = if seed {
                book.seed_if_absent(entry.clone())
            } else {
                book.record_probe(entry.clone())
            };
            if inserted && changed {
                let callback = sink
                    .lock()
                    .map_err(|_| InventoryError::Unavailable)?
                    .clone();
                if let Some(callback) = callback {
                    callback(entry);
                }
            }
            Ok(inserted)
        })
        .await
        .unwrap_or(false)
    }

    pub async fn platform_list(&self) -> Result<Vec<HostPlatformView>> {
        let book = Arc::clone(&self.platform);
        self.run(move |store| {
            let book = book.lock().map_err(|_| InventoryError::Unavailable)?;
            Ok(store
                .list()
                .into_iter()
                .filter_map(|host| book.get(&host.host_id, host.generation).cloned())
                .collect())
        })
        .await
    }
    /// Receives one `HostReachability` per state change (never for a repeated state).
    pub fn set_reachability_sink(&mut self, sink: ReachabilitySink) {
        self.reachability_sink = Some(sink);
    }
    /// Test/audit hook: whether a production reachability sink was installed.
    pub fn has_reachability_sink(&self) -> bool {
        self.reachability_sink.is_some()
    }
    /// Records a reachability observation for one exact host generation and keeps the
    /// legacy `HostView.online` flag equal to `state == Online`. An observation for a
    /// generation that is no longer current (re-paired, forgotten, revoked) is dropped
    /// silently and returns false. The sink fires only when the state changed, inside the
    /// inventory gate, so events leave in the same order the book records them.
    pub async fn record_reachability(
        &self,
        host_id: String,
        generation: Epoch,
        state: ReachabilityState,
        last_error: Option<String>,
    ) -> bool {
        let book = Arc::clone(&self.reachability);
        let sink = self.reachability_sink.clone();
        // Validation, the legacy flag, the book update, the timestamp and the publish all
        // share the inventory gate (a blocking thread, no .await inside). Two racing records
        // therefore publish in book order, and the later event always carries the later
        // checked_at_ms, so the UI cannot keep a state the book has already replaced.
        self.run(move |store| {
            store.set_online(&host_id, generation, state == ReachabilityState::Online)?;
            let mut book = book.lock().map_err(|_| InventoryError::Unavailable)?;
            let entry = HostReachability {
                host_id,
                generation,
                state,
                checked_at_ms: now_ms(),
                last_error,
            };
            if book.record(entry.clone()) {
                if let Some(sink) = &sink {
                    sink(entry);
                }
            }
            Ok(())
        })
        .await
        .is_ok()
    }
    /// One entry per listed paired host; a host with no observation for its current
    /// generation reports `Checking`, never `Online`.
    pub async fn reachability_list(&self) -> Result<Vec<HostReachability>> {
        let book = Arc::clone(&self.reachability);
        self.run(move |store| {
            let book = book.lock().map_err(|_| InventoryError::Unavailable)?;
            Ok(store
                .list()
                .into_iter()
                .map(|host| {
                    book.get(&host.host_id, host.generation)
                        .cloned()
                        .unwrap_or_else(|| {
                            HostReachability::checking(host.host_id, host.generation)
                        })
                })
                .collect())
        })
        .await
    }
    fn drop_reachability(&self, host_id: &str) {
        if let Ok(mut book) = self.reachability.lock() {
            book.remove(host_id);
        }
    }
    pub(crate) fn subscribe_authority(&self) -> tokio::sync::watch::Receiver<(u64, String)> {
        self.authority_changes.subscribe()
    }
    fn authority_changed(&self, host: &str) {
        self.authority_changes
            .send_modify(|event| *event = (event.0.wrapping_add(1), host.to_owned()));
    }
    /// Test/audit hook: whether a production event sink was installed.
    pub fn has_event_sink(&self) -> bool {
        self.event_sink.is_some()
    }
    #[cfg(test)]
    pub(crate) fn open_test_loopback(directory: PathBuf) -> Self {
        let mut service = Self::open(directory.clone());
        service.inventory.lock().unwrap().loopback_http = true;
        service.loopback_http = true;
        service
    }
    #[cfg(all(test, unix))]
    pub(crate) async fn test_capture(
        &self,
        host: String,
        generation: Epoch,
    ) -> Result<inventory::CredentialLease> {
        self.run(move |store| store.capture(&host, generation))
            .await
    }
    pub(crate) async fn capture_operation(
        &self,
        host: String,
        generation: Epoch,
    ) -> Result<(HostView, inventory::CredentialLease)> {
        self.run(move |store| {
            super::home_route::open(store.directory(), &host);
            Ok((
                store.read_verified(&host, generation)?,
                store.capture(&host, generation)?,
            ))
        })
        .await
    }
    /// Stores the token the host rotated for `previous`. Best effort: on any failure the
    /// previous token stays stored and keeps working until its expiry, and the next reconnect
    /// answers the same successor again.
    pub(crate) async fn adopt_rotated_token(
        &self,
        host: String,
        generation: Epoch,
        previous: String,
        fresh: String,
    ) {
        if let Err(error) = self
            .run(move |store| store.replace_rotated_token(&host, generation, &previous, &fresh))
            .await
        {
            tracing::warn!("paired host token rotation not stored: {}", error.code);
        }
    }
    pub(crate) async fn current_generation(&self, host: String, generation: Epoch) -> Result<()> {
        #[cfg(test)]
        {
            let gate = self.verification_gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = release.await;
            }
        }
        self.run(move |store| store.read_verified(&host, generation).map(|_| ()))
            .await
    }
    #[cfg(test)]
    pub(crate) fn test_hold_verification(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, observed) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        *self.verification_gate.lock().unwrap() = Some((entered, held));
        (observed, release)
    }
    #[cfg(test)]
    pub(crate) fn test_authority_event(&self, host: &str) {
        self.authority_changed(host);
    }
    pub async fn available(&self) -> bool {
        self.run(|store| store.generation_snapshot().map(|_| ()))
            .await
            .is_ok()
    }
    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Inventory) -> std::result::Result<T, InventoryError>
            + Send
            + 'static,
    ) -> Result<T> {
        let inventory = Arc::clone(&self.inventory);
        let (result, external) = crate::ipc::run_blocking(move || {
            let mut external = ExternalChange::default();
            let result = (|| {
                let mut owner = inventory.lock().map_err(|_| InventoryError::Unavailable)?;
                let loaded_now = owner.inventory.is_none();
                if loaded_now {
                    #[cfg(test)]
                    let loaded = if owner.loopback_http {
                        Inventory::open_test_loopback(&owner.directory)
                    } else {
                        Inventory::open(&owner.directory)
                    };
                    #[cfg(not(test))]
                    let loaded = Inventory::open(&owner.directory);
                    // A failed load is not cached: the file can be repaired out-of-band
                    // (a stale row, a hand-fix after a crash), and keeping the error for
                    // the daemon's lifetime would make that repair invisible.
                    match loaded {
                        Ok(inventory) => owner.inventory = Some(Ok(inventory)),
                        Err(error) => return Err(error),
                    }
                }
                let store = owner
                    .inventory
                    .as_mut()
                    .expect("loaded under gate")
                    .as_mut()
                    .map_err(|error| *error)?;
                if !loaded_now {
                    // Another process may have rewritten the file since the last call
                    // (`ferryx-cli cloud`, a handover peer). An invalid file fences the store,
                    // which is logged and which every operation reports itself; a fenced store
                    // is re-read here on every call, so a later valid write lifts the fence.
                    let _ = store.sync_with_disk();
                }
                let result = operation(&mut *store);
                external = store.take_external_change();
                result
            })();
            Ok((result, external))
        })
        .await
        .map_err(|_| ServiceError::unavailable())?;
        self.announce_external_change(external);
        result.map_err(Into::into)
    }
    /// Applies what another process changed in the file to this process's state: a superseded
    /// host loses its direct worker, relay streams, reachability and platform view exactly as an
    /// in-process forget or revoke would, and listeners read the list again.
    fn announce_external_change(&self, change: ExternalChange) {
        for (host_id, generation) in &change.superseded {
            stop_direct(&GLOBAL_DIRECT_ROUTES, host_id, generation.0);
            super::relay_mux::evict_generation(host_id, generation.0);
            super::secure_http::evict_sessions(host_id, Some(generation.0));
            self.drop_reachability(host_id);
            if let Ok(mut platform) = self.platform.lock() {
                platform.remove(host_id);
            }
            self.authority_changed(host_id);
        }
        if let (true, Some(sink)) = (change.refreshed, &self.event_sink) {
            sink(InventoryChangeEvent {
                r#type: "reset".into(),
                host: None,
                host_id: None,
                generation: None,
            });
        }
    }
    fn origin(&self, value: &str) -> Result<String> {
        #[cfg(test)]
        if self.loopback_http {
            return inventory::normalize_test_loopback_origin(value).map_err(Into::into);
        }
        inventory::normalize_origin(value).map_err(Into::into)
    }
    pub async fn list(&self) -> Result<Vec<HostView>> {
        self.run(|store| Ok(store.list())).await
    }
    /// The hosts, or the fence error while the file is invalid. One read checks both, so a file
    /// that turns invalid between a fence check and a list cannot list every host as unknown.
    pub async fn list_unfenced(&self) -> Result<Vec<HostView>> {
        self.run(|store| {
            store.generation_snapshot()?;
            Ok(store.list())
        })
        .await
    }
    /// Records the home relay the canonical relay just published for hosts of this inventory.
    /// Best effort: without one the canonical relay is dialed, which reaches every host.
    pub(crate) async fn learn_homes(
        &self,
        homes: Vec<(String, Option<crate::remote::protocol::HomeRelay>)>,
    ) {
        let ids: Vec<String> = homes.iter().map(|(host_id, _)| host_id.clone()).collect();
        let opened = self
            .run(move |store| {
                for host_id in &ids {
                    super::home_route::open(store.directory(), host_id);
                }
                Ok(())
            })
            .await;
        if opened.is_ok() {
            for (host_id, home) in homes {
                super::home_route::learn(&host_id, home).await;
            }
        }
    }
    /// The private directory holding this inventory; daemon state about paired hosts lives
    /// beside it. `None` when the inventory lock is poisoned.
    pub(crate) async fn data_directory(&self) -> Option<PathBuf> {
        let inventory = Arc::clone(&self.inventory);
        crate::ipc::run_blocking(move || {
            Ok(inventory.lock().ok().map(|owner| owner.directory.clone()))
        })
        .await
        .ok()
        .flatten()
    }
    pub(crate) async fn paired_machine_epochs(
        &self,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        self.run(|store| Ok(store.paired_machine_epochs())).await
    }
    /// The rows this account's reconcile may forget: every paired host the inventory itself
    /// says came from an account attach ([`inventory::Record::attach`] is set), which is how a
    /// manual PIN pairing is never pruned. The snapshot's generation is the one `forget` must
    /// name; a host re-paired between the snapshot and the forget fails that fence and stays.
    pub(crate) async fn account_sourced_hosts(&self) -> Result<Vec<HostView>> {
        self.run(|store| {
            let attached: std::collections::HashSet<String> =
                store.account_sourced_host_ids().into_iter().collect();
            Ok(store
                .list()
                .into_iter()
                .filter(|host| attached.contains(&host.host_id))
                .collect())
        })
        .await
    }
    /// Records the origins `host_id` reported for itself, under the generation that observed them.
    ///
    /// The caller is the machine's own gateway announcing where it can be reached, so the entries
    /// are a hint for racing paths and never grounds for trust: the attach handshake still proves
    /// identity. A publication against a stale generation is refused, which is what stops a
    /// forgotten or re-paired host from keeping reachability it no longer owns.
    pub async fn publish_origins(
        &self,
        host_id: String,
        generation: Epoch,
        origins: Vec<crate::paired_host::inventory::PublishedOrigin>,
    ) -> Result<()> {
        self.run(move |store| store.publish_origins(&host_id, generation, origins))
            .await
    }
    /// Stores `ssh_host_id` as this generation's SSH route after an SSH forward to it won a
    /// handshake bound to the host's `machine_id`, so the saved SSH host and the paired machine
    /// stay one machine across restarts. Publishes an `update` when the link changed.
    pub async fn adopt_verified_ssh_link(
        &self,
        host_id: String,
        generation: Epoch,
        ssh_host_id: String,
    ) -> Result<()> {
        let view = self
            .run(move |store| {
                let current = store.read_verified(&host_id, generation)?;
                if current.ssh_host_id.as_deref() == Some(ssh_host_id.as_str()) {
                    return Ok(None);
                }
                store.set_ssh_host_id(&host_id, generation, Some(ssh_host_id))?;
                store.read_verified(&host_id, generation).map(Some)
            })
            .await?;
        if let (Some(view), Some(sink)) = (view, &self.event_sink) {
            sink(InventoryChangeEvent {
                r#type: "update".into(),
                host_id: Some(view.host_id.clone()),
                generation: Some(view.generation.0.to_string()),
                host: Some(view),
            });
        }
        Ok(())
    }
    /// Records what the host advertised about itself during a round-trip that just succeeded.
    ///
    /// Best-effort by construction: the pairing or migration it follows has already been
    /// committed, so a refused publication (a concurrent re-pair bumped the generation) must
    /// not fail the caller. The origins are only a routing hint, and the relay still covers a
    /// host whose hints could not be stored.
    async fn adopt_advertised_origins(
        &self,
        host_id: String,
        generation: Epoch,
        origins: Vec<crate::paired_host::inventory::PublishedOrigin>,
    ) {
        if origins.is_empty() {
            return;
        }
        if let Err(error) = self
            .publish_origins(host_id.clone(), generation, origins)
            .await
        {
            tracing::debug!(
                host_id = %host_id,
                generation = generation.0,
                "advertised origins not stored: {error:?}"
            );
        }
    }
    pub async fn read(&self, request: MigrationReceipt) -> Result<HostView> {
        self.run(move |store| store.read_verified(&request.host_id, request.generation))
            .await
    }
    pub async fn forget(&self, host_id: String, expected: Epoch) -> Result<()> {
        let host_id_clone = host_id.clone();
        let platform = Arc::clone(&self.platform);
        self.run(move |store| {
            let mut platform = platform.lock().map_err(|_| InventoryError::Unavailable)?;
            store.forget(&host_id, expected)?;
            super::home_route::forget(store.directory(), &host_id);
            platform.remove(&host_id);
            Ok(())
        })
        .await?;
        // Synchronously drop the forgotten credential's direct worker and route.
        stop_direct(&GLOBAL_DIRECT_ROUTES, &host_id_clone, expected.0);
        super::relay_mux::evict_host(&host_id_clone);
        super::secure_http::evict_sessions(&host_id_clone, None);
        self.drop_reachability(&host_id_clone);
        self.authority_changed(&host_id_clone);
        if let Some(sink) = &self.event_sink {
            sink(InventoryChangeEvent {
                r#type: "forget".into(),
                host: None,
                host_id: Some(host_id_clone),
                generation: Some(expected.0.to_string()),
            });
        }
        Ok(())
    }

    /// Unconditionally revokes one exact generation: marks it Revoked, clears its device
    /// token and bumps the generation. Only for an auth failure a fresh re-check already
    /// confirmed; every auth-failure caller goes through
    /// [`super::client::MachineClient::confirm_and_revoke`], which calls this.
    /// `confirming_code` is the re-check's error code (UNAUTHORIZED or TOKEN_EXPIRED).
    pub(crate) async fn revoke_confirmed_auth_failure(
        &self,
        host_id: String,
        generation: Epoch,
        confirming_code: &str,
    ) {
        let view = {
            let id = host_id.clone();
            let platform = Arc::clone(&self.platform);
            self.run(move |store| {
                let mut platform = platform.lock().map_err(|_| InventoryError::Unavailable)?;
                store.mark_auth_unavailable(&id, generation, true)?;
                platform.remove(&id);
                store
                    .list()
                    .into_iter()
                    .find(|v| v.host_id == id)
                    .ok_or(InventoryError::Unavailable)
            })
            .await
        };
        if let Err(error) = &view {
            tracing::info!(
                host_id = %host_id,
                generation = generation.0,
                confirming_code,
                error = %error.code,
                "paired host revoke skipped: inventory refused the confirmed revoke"
            );
        }
        if let Ok(view) = view {
            tracing::warn!(
                host_id = %host_id,
                generation = generation.0,
                confirming_code,
                "paired host revoked after a confirmed auth failure; device token cleared"
            );
            self.drop_reachability(&host_id);
            self.authority_changed(&host_id);
            // Only the revoked (captured) generation is stopped; a newer worker survives.
            stop_direct(&GLOBAL_DIRECT_ROUTES, &host_id, generation.0);
            super::relay_mux::evict_generation(&host_id, generation.0);
            super::secure_http::evict_sessions(&host_id, Some(generation.0));
            let generation = view.generation.0.to_string();
            if let Some(sink) = &self.event_sink {
                sink(InventoryChangeEvent {
                    r#type: "revoke".into(),
                    host: Some(view),
                    host_id: Some(host_id),
                    generation: Some(generation),
                });
            }
        }
    }
    async fn json<T: DeserializeOwned>(&self, request: reqwest::RequestBuilder) -> Result<T> {
        let response = match request.send().await {
            Ok(resp) => resp,
            Err(e) => {
                if e.is_timeout() {
                    return Err(ServiceError {
                        code: "TIMEOUT".into(),
                        message: "Request timed out".into(),
                        details: None,
                        retryable: Some(true),
                    });
                }
                return Err(ServiceError {
                    code: "TRANSPORT".into(),
                    message: "Transport connection failed".into(),
                    details: None,
                    retryable: Some(true),
                });
            }
        };

        let status = response.status();
        const LIMIT: usize = 64 * 1024;
        if response
            .content_length()
            .is_some_and(|size| size > LIMIT as u64)
        {
            if !status.is_success() {
                return Err(map_http_error(status, &[]));
            }
            return Err(ServiceError {
                code: "MALFORMED_RESPONSE".into(),
                message: "Response payload exceeds maximum allowed size".into(),
                details: None,
                retryable: Some(false),
            });
        }

        let mut bytes = Vec::new();
        let mut stream = response;
        while let Some(chunk) = stream.chunk().await.map_err(|e| {
            if e.is_timeout() {
                ServiceError {
                    code: "TIMEOUT".into(),
                    message: "Response stream timed out".into(),
                    details: None,
                    retryable: Some(true),
                }
            } else {
                ServiceError {
                    code: "TRANSPORT".into(),
                    message: "Transport stream error".into(),
                    details: None,
                    retryable: Some(true),
                }
            }
        })? {
            if bytes.len() + chunk.len() > LIMIT {
                if !status.is_success() {
                    return Err(map_http_error(status, &bytes));
                }
                return Err(ServiceError {
                    code: "MALFORMED_RESPONSE".into(),
                    message: "Response payload exceeds maximum allowed size".into(),
                    details: None,
                    retryable: Some(false),
                });
            }
            bytes.extend_from_slice(&chunk);
        }

        if !status.is_success() {
            return Err(map_http_error(status, &bytes));
        }

        serde_json::from_slice(&bytes).map_err(|e| ServiceError {
            code: "MALFORMED_RESPONSE".into(),
            message: format!("Failed to parse response JSON: {e}"),
            details: None,
            retryable: Some(false),
        })
    }
    async fn authenticate(
        &self,
        origin: &str,
        machine: &str,
        token: &str,
    ) -> Result<(
        GrantScope,
        Vec<crate::paired_host::inventory::PublishedOrigin>,
    )> {
        if token.is_empty() || token.len() > 8192 || !token.bytes().all(|b| (33..=126).contains(&b))
        {
            return Err(ServiceError::invalid());
        }
        let host_id = inventory::host_key(origin, machine)?;
        let caps: crate::remote::machine_protocol::Capabilities = self
            .json(
                self.http
                    .get(format!("{host_id}/api/v1/capabilities"))
                    .header(
                        super::secure_http::CLIENT_BUILD_HEADER,
                        super::secure_http::CLIENT_BUILD,
                    )
                    .bearer_auth(token),
            )
            .await?;
        if caps.machine_id != machine
            || (caps.access_scope == crate::remote::machine_protocol::AccessScope::Machine
                && caps.permission != crate::remote::machine_protocol::Permission::Control)
        {
            return Err(InventoryError::Unauthorized.into());
        }
        let scope = match caps.access_scope {
            crate::remote::machine_protocol::AccessScope::Machine => GrantScope::Machine,
            crate::remote::machine_protocol::AccessScope::Mirror => GrantScope::Mirror,
        };
        Ok((scope, caps.published_origins))
    }
    pub async fn pair(&self, request: PairRequest) -> Result<HostView> {
        let mut host = tokio::time::timeout(Duration::from_secs(30), self.pair_inner(request))
            .await
            .map_err(|_| ServiceError {
                code: "TIMEOUT".into(),
                message: "Pairing operation timed out after 30 seconds".into(),
                details: None,
                retryable: Some(true),
            })??;
        // The authenticate round-trip just reached the host.
        if self
            .record_reachability(
                host.host_id.clone(),
                host.generation,
                ReachabilityState::Online,
                None,
            )
            .await
        {
            host.online = true;
        }
        // Re-pair supersedes every older credential generation; keep the fresh one.
        stop_direct(
            &GLOBAL_DIRECT_ROUTES,
            &host.host_id,
            host.generation.0.saturating_sub(1),
        );
        self.authority_changed(&host.host_id);
        if let Some(sink) = &self.event_sink {
            sink(InventoryChangeEvent {
                r#type: "pair".into(),
                host: Some(host.clone()),
                host_id: Some(host.host_id.clone()),
                generation: Some(host.generation.0.to_string()),
            });
        }
        Ok(host)
    }
    async fn pair_inner(&self, request: PairRequest) -> Result<HostView> {
        let origin = self.origin(&request.relay_origin)?;
        let label = &request.display_label;
        if label.is_empty() || label.len() > 256 || label.chars().any(char::is_control) {
            return Err(ServiceError::invalid());
        }
        if request.pin.0.is_empty()
            || request.pin.0.len() > 256
            || !request
                .pin
                .0
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(ServiceError::invalid());
        }
        let snapshot = self.run(|store| store.generation_snapshot()).await?;
        // This client's attach key goes with the PIN so a machine-scope grant can address sealed
        // vault leases to it. A key that cannot be loaded only means no key is offered.
        let attach_public_key =
            tokio::task::spawn_blocking(super::secure_http::client_attach_public_key)
                .await
                .ok()
                .and_then(|loaded| loaded.ok());
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Exchange {
            token: Secret,
            machine_id: String,
            device: crate::remote::auth::DeviceInfo,
            #[serde(flatten)]
            home: Option<crate::remote::protocol::HomeRelay>,
        }
        let exchanged: Exchange = self.json(self.http.post(format!("{origin}/api/v1/pair/exchange"))
            .header("content-type", "application/json")
            .header(super::secure_http::CLIENT_BUILD_HEADER, super::secure_http::CLIENT_BUILD)
            // The relay reads `pin`; the direct gateway's `PairExchangeRequest` requires
            // `code`, so send both. `normalize_origin` admits a loopback http origin only
            // under the insecure opt-in, which is exactly the direct-pairing path.
            .body(serde_json::to_vec(&serde_json::json!({"pin": request.pin.0, "code": request.pin.0, "deviceName": "Ferryx Desktop", "attachPublicKey": attach_public_key})).map_err(|_| ServiceError::invalid())?)).await?;
        let (grant_scope, advertised_origins) = self
            .authenticate(&origin, &exchanged.machine_id, &exchanged.token.0)
            .await?;
        let issued_scope = match exchanged.device.access_scope {
            crate::remote::auth::DeviceAccessScope::Machine => GrantScope::Machine,
            crate::remote::auth::DeviceAccessScope::Mirror => GrantScope::Mirror,
        };
        if issued_scope != grant_scope {
            return Err(InventoryError::Unauthorized.into());
        }
        let host_id = inventory::host_key(&origin, &exchanged.machine_id)?;
        let device_id = Some(exchanged.device.id);
        let pairing = Pairing {
            relay_origin: origin,
            machine_id: exchanged.machine_id,
            display_label: request.display_label,
            grant_scope,
            device_token: exchanged.token.0,
        };
        let host_id_for_origins = host_id.clone();
        let host = self
            .run(move |store| {
                if store.generation_snapshot()?.get(&host_id) != snapshot.get(&host_id) {
                    return Err(InventoryError::StaleGeneration);
                }
                store.pair_with_device(&pairing, device_id)
            })
            .await?;
        self.adopt_advertised_origins(host_id_for_origins, host.generation, advertised_origins)
            .await;
        self.learn_homes(vec![(host.host_id.clone(), exchanged.home)])
            .await;
        Ok(host)
    }
    pub async fn migrate_legacy(&self, request: MigrationRequest) -> Result<MigrationReceipt> {
        let (receipt, mut view) =
            tokio::time::timeout(Duration::from_secs(20), self.migrate_inner(request))
                .await
                .map_err(|_| ServiceError::migration())?
                .map_err(|_| ServiceError::migration())?;
        // The authenticate round-trip just reached the host.
        if self
            .record_reachability(
                receipt.host_id.clone(),
                receipt.generation,
                ReachabilityState::Online,
                None,
            )
            .await
        {
            view.online = true;
        }
        // A same-generation receipt (already migrated) keeps its current route.
        stop_direct(
            &GLOBAL_DIRECT_ROUTES,
            &receipt.host_id,
            receipt.generation.0.saturating_sub(1),
        );
        let generation = receipt.generation.0.to_string();
        self.authority_changed(&receipt.host_id);
        if let Some(sink) = &self.event_sink {
            sink(InventoryChangeEvent {
                r#type: "migrate".into(),
                host: Some(view),
                host_id: Some(receipt.host_id.clone()),
                generation: Some(generation),
            });
        }
        Ok(receipt)
    }
    pub async fn redeem_grant(&self, request: RedeemGrantRequest) -> Result<HostView> {
        let host = tokio::time::timeout(Duration::from_secs(45), self.redeem_inner(request))
            .await
            .map_err(|_| ServiceError {
                code: "TIMEOUT".into(),
                message: "Grant redemption timed out after 45 seconds".into(),
                details: None,
                retryable: Some(true),
            })??;
        Ok(self.announce_paired(host).await)
    }
    /// Publishes a pairing whose capabilities round-trip inside the attach tunnel just reached
    /// the host: marks it online, drops the previous generation's direct route and announces it.
    async fn announce_paired(&self, mut host: HostView) -> HostView {
        if self
            .record_reachability(
                host.host_id.clone(),
                host.generation,
                ReachabilityState::Online,
                None,
            )
            .await
        {
            host.online = true;
        }
        stop_direct(
            &GLOBAL_DIRECT_ROUTES,
            &host.host_id,
            host.generation.0.saturating_sub(1),
        );
        self.authority_changed(&host.host_id);
        if let Some(sink) = &self.event_sink {
            sink(InventoryChangeEvent {
                r#type: "pair".into(),
                host: Some(host.clone()),
                host_id: Some(host.host_id.clone()),
                generation: Some(host.generation.0.to_string()),
            });
        }
        host
    }
    /// Every saved row for `machine_id`, whatever relay origin it was paired through.
    pub(crate) async fn rows_for_machine(&self, machine_id: String) -> Result<Vec<HostView>> {
        self.run(move |store| {
            Ok(store
                .list()
                .into_iter()
                .filter(|row| row.machine_id == machine_id)
                .collect())
        })
        .await
    }
    /// The generation the row `relay_origin` + `machine_id` holds now (also after a forget), so
    /// a pairing that started from it can refuse to overwrite a concurrent re-pair.
    pub(crate) async fn generation_for(
        &self,
        relay_origin: &str,
        machine_id: &str,
    ) -> Result<Option<Epoch>> {
        let host_id = inventory::host_key(&self.origin(relay_origin)?, machine_id)?;
        self.run(move |store| Ok(store.generation_snapshot()?.get(&host_id).copied()))
            .await
    }
    /// Pairs a machine reached over an SSH forward and links the SSH host to it in the same
    /// inventory record. `pairing` must come from an exchange and capabilities round-trip that
    /// ran inside a Noise IK attach bound to `pairing.machine_id` and `attach`.
    pub(crate) async fn pair_ssh_linked(
        &self,
        mut pairing: Pairing,
        device_id: String,
        attach: inventory::HostAttach,
        ssh_host_id: String,
        expected_generation: Option<Epoch>,
        advertised_origins: Vec<crate::paired_host::inventory::PublishedOrigin>,
    ) -> Result<HostView> {
        pairing.relay_origin = self.origin(&pairing.relay_origin)?;
        let host_id = inventory::host_key(&pairing.relay_origin, &pairing.machine_id)?;
        let host = self
            .run(move |store| {
                if store.generation_snapshot()?.get(&host_id).copied() != expected_generation {
                    return Err(InventoryError::StaleGeneration);
                }
                let paired =
                    store.pair_ssh_attached(&pairing, Some(device_id), attach, ssh_host_id)?;
                store.read_verified(&paired.host_id, paired.generation)
            })
            .await?;
        self.adopt_advertised_origins(host.host_id.clone(), host.generation, advertised_origins)
            .await;
        Ok(self.announce_paired(host).await)
    }
    #[cfg(test)]
    pub(crate) async fn test_pair(&self, pairing: Pairing) -> Result<HostView> {
        self.run(move |store| store.pair(&pairing)).await
    }
    #[cfg(test)]
    pub(crate) async fn test_pair_attached(
        &self,
        pairing: Pairing,
        attach: inventory::HostAttach,
    ) -> Result<HostView> {
        self.run(move |store| store.pair_attached(&pairing, None, attach))
            .await
    }
    async fn redeem_inner(&self, request: RedeemGrantRequest) -> Result<HostView> {
        use super::secure_http::SecureHttpSession;
        let origin = self.origin(&request.relay_origin)?;
        let host_id = inventory::host_key(&origin, &request.machine_id)?;
        let label = &request.display_label;
        if label.is_empty()
            || label.len() > 256
            || label.chars().any(char::is_control)
            || !token_ok(&request.pairing_token.0)
            || !token_ok(&request.account_session_token.0)
        {
            return Err(ServiceError::invalid());
        }
        let attach = inventory::HostAttach {
            machine_attach_public_key: request.machine_attach_public_key,
            enrollment_epoch: request.enrollment_epoch,
        };
        if !attach.is_valid() {
            return Err(ServiceError::invalid());
        }
        let snapshot = self.run(|store| store.generation_snapshot()).await?;
        let client_error = |error: super::client::ClientError| {
            ServiceError::new(error.code, "paired host grant redemption failed")
        };
        // Grant redemption creates the host record, so there is no host id to race a direct
        // route with yet: this attach is relay-only by construction.
        let mut session = SecureHttpSession::establish(
            &self.http,
            None,
            &origin,
            &request.account_session_token.0,
            &request.machine_id,
            &attach,
            // Pairing runs before this machine has published any origin for the new device.
            &[],
        )
        .await
        .map_err(client_error)?;
        const LIMIT: usize = 64 * 1024;
        let build = || {
            (
                "X-Ferryx-Client-Build",
                super::secure_http::CLIENT_BUILD.to_owned(),
            )
        };
        let exchange_body = serde_json::to_vec(&serde_json::json!({
            "code": request.pairing_token.0,
            "deviceName": label,
        }))
        .map_err(|_| ServiceError::invalid())?;
        let (exchange, reusable) = session
            .request(
                "POST",
                "/api/v1/pair/exchange",
                &[("Content-Type", "application/json".to_owned()), build()],
                Some(exchange_body.as_slice()),
                LIMIT,
            )
            .await
            .map_err(|(error, _)| client_error(error))?;
        let exchanged = read_exchange(&exchange, &request.machine_id)?;
        // Verify the issued credential inside the same tunnel, or a fresh one if the
        // gateway closed the connection after the exchange.
        if !reusable {
            session = SecureHttpSession::establish(
                &self.http,
                None,
                &origin,
                &exchanged.token.0,
                &request.machine_id,
                &attach,
                &[],
            )
            .await
            .map_err(client_error)?;
        }
        let (caps, _) = session
            .request(
                "GET",
                "/api/v1/capabilities",
                &[
                    ("Authorization", format!("Bearer {}", exchanged.token.0)),
                    build(),
                ],
                None,
                LIMIT,
            )
            .await
            .map_err(|(error, _)| client_error(error))?;
        drop(session);
        let (caps, grant_scope) = read_capabilities(&caps, &request.machine_id)?;
        let device_id = Some(exchanged.device.id);
        let pairing = Pairing {
            relay_origin: origin,
            machine_id: request.machine_id,
            display_label: request.display_label,
            grant_scope,
            device_token: exchanged.token.0,
        };
        let advertised_origins = caps.published_origins;
        let host_id_for_origins = host_id.clone();
        let host = self
            .run(move |store| {
                if store.generation_snapshot()?.get(&host_id) != snapshot.get(&host_id) {
                    return Err(InventoryError::StaleGeneration);
                }
                store.pair_attached(&pairing, device_id, attach)
            })
            .await?;
        self.adopt_advertised_origins(host_id_for_origins, host.generation, advertised_origins)
            .await;
        Ok(host)
    }
    async fn migrate_inner(
        &self,
        request: MigrationRequest,
    ) -> Result<(MigrationReceipt, HostView)> {
        let origin = self.origin(&request.relay_origin)?;
        let host_id = inventory::host_key(&origin, &request.machine_id)?;
        let snapshot = self.run(|store| store.generation_snapshot()).await?;
        let (grant_scope, advertised_origins) = self
            .authenticate(&origin, &request.machine_id, &request.device_token.0)
            .await?;
        let legacy = LegacyCredential {
            host_id,
            pairing: Pairing {
                relay_origin: origin,
                machine_id: request.machine_id,
                display_label: request.display_label,
                grant_scope,
                device_token: request.device_token.0,
            },
        };
        let (receipt, view) = self
            .run(move |store| {
                if store.generation_snapshot()?.get(&legacy.host_id)
                    != snapshot.get(&legacy.host_id)
                {
                    return Err(InventoryError::MigrationPending);
                }
                let receipt = store.migrate_copy(&legacy)?;
                let view = store
                    .list()
                    .into_iter()
                    .find(|v| v.host_id == receipt.host_id)
                    .ok_or(InventoryError::MigrationPending)?;
                Ok((receipt, view))
            })
            .await?;
        self.adopt_advertised_origins(
            receipt.host_id.clone(),
            receipt.generation,
            advertised_origins,
        )
        .await;
        Ok((receipt, view))
    }
}

fn token_ok(value: &str) -> bool {
    !value.is_empty() && value.len() <= 8192 && value.bytes().all(|b| (33..=126).contains(&b))
}

fn ensure_success(response: &super::secure_http::HttpResponse) -> Result<()> {
    if (200..300).contains(&response.status) {
        return Ok(());
    }
    let status =
        reqwest::StatusCode::from_u16(response.status).unwrap_or(reqwest::StatusCode::BAD_GATEWAY);
    Err(map_http_error(status, &response.body))
}

fn malformed(message: &str) -> ServiceError {
    ServiceError {
        code: "MALFORMED_RESPONSE".into(),
        message: message.into(),
        details: None,
        retryable: Some(false),
    }
}

/// What `/api/v1/pair/exchange` issues for a redeemed pairing code.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Exchange {
    pub(crate) token: Secret,
    pub(crate) machine_id: String,
    pub(crate) device: crate::remote::auth::DeviceInfo,
}

/// The exchange answered inside an attach bound to `machine_id`, refused unless it names that
/// machine and carries a well-formed token.
pub(crate) fn read_exchange(
    response: &super::secure_http::HttpResponse,
    machine_id: &str,
) -> Result<Exchange> {
    ensure_success(response)?;
    let exchanged: Exchange = serde_json::from_slice(&response.body)
        .map_err(|_| malformed("Failed to parse pairing exchange"))?;
    if exchanged.machine_id != machine_id || !token_ok(&exchanged.token.0) {
        return Err(InventoryError::Unauthorized.into());
    }
    Ok(exchanged)
}

/// The capabilities answered inside an attach bound to `machine_id`, with the grant scope they
/// prove. A machine-scope credential without control permission is refused.
pub(crate) fn read_capabilities(
    response: &super::secure_http::HttpResponse,
    machine_id: &str,
) -> Result<(crate::remote::machine_protocol::Capabilities, GrantScope)> {
    use crate::remote::machine_protocol::{AccessScope, Capabilities, Permission};
    ensure_success(response)?;
    let caps: Capabilities = serde_json::from_slice(&response.body)
        .map_err(|_| malformed("Failed to parse capabilities"))?;
    if caps.machine_id != machine_id
        || (caps.access_scope == AccessScope::Machine && caps.permission != Permission::Control)
    {
        return Err(InventoryError::Unauthorized.into());
    }
    let scope = match caps.access_scope {
        AccessScope::Machine => GrantScope::Machine,
        AccessScope::Mirror => GrantScope::Mirror,
    };
    Ok((caps, scope))
}

fn map_http_error(status: reqwest::StatusCode, bytes: &[u8]) -> ServiceError {
    let json_obj = serde_json::from_slice::<serde_json::Value>(bytes).ok();

    // Check for explicit code in JSON response
    let explicit_code = json_obj.as_ref().and_then(|v| {
        v.get("code")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                v.get("error").and_then(|e| {
                    if let Some(s) = e.as_str() {
                        if s.chars()
                            .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
                        {
                            Some(s)
                        } else {
                            None
                        }
                    } else if let Some(err_obj) = e.as_object() {
                        err_obj.get("code").and_then(serde_json::Value::as_str)
                    } else {
                        None
                    }
                })
            })
    });

    // Extract message if present
    let raw_message = json_obj
        .as_ref()
        .and_then(|v| {
            v.get("message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| v.get("error").and_then(serde_json::Value::as_str))
                .or_else(|| {
                    v.get("error")
                        .and_then(serde_json::Value::as_object)
                        .and_then(|err_obj| {
                            err_obj.get("message").and_then(serde_json::Value::as_str)
                        })
                })
        })
        .or_else(|| {
            if !bytes.is_empty() && bytes.len() <= 2048 {
                std::str::from_utf8(bytes).ok()
            } else {
                None
            }
        });

    // Map to canonical code and retryable flag
    let (code, retryable) = if let Some(code) = explicit_code {
        match code {
            "PIN_EXPIRED" | "EXPIRED_PIN" => ("PIN_EXPIRED", false),
            "INVALID_PIN" | "INVALID_CODE" => ("INVALID_PIN", false),
            "PIN_NOT_FOUND" => ("PIN_NOT_FOUND", false),
            "pairing_rate_limited" | "RATE_LIMITED" => ("RATE_LIMITED", true),
            "WRONG_RELAY" | "INVALID_RELAY_ORIGIN" => ("WRONG_RELAY", false),
            "MACHINE_GRANT_REQUIRED" => ("MACHINE_GRANT_REQUIRED", false),
            "UNAUTHORIZED" | "PAIRED_HOST_UNAUTHORIZED" => ("UNAUTHORIZED", false),
            "SERVICE_UNAVAILABLE" | "MACHINE_SERVICE_UNAVAILABLE" => ("SERVICE_UNAVAILABLE", true),
            "TIMEOUT" => ("TIMEOUT", true),
            other => (other, is_retryable_http_status(status.as_u16())),
        }
    } else {
        match status.as_u16() {
            400 => {
                if raw_message.is_some_and(|m| {
                    let lower = m.to_ascii_lowercase();
                    lower.contains("pin") || lower.contains("code")
                }) {
                    ("INVALID_PIN", false)
                } else {
                    ("PAIRED_HOST_INVALID_INPUT", false)
                }
            }
            401 | 403 => {
                if raw_message.is_some_and(|m| m.to_ascii_lowercase().contains("expired")) {
                    ("PIN_EXPIRED", false)
                } else {
                    ("UNAUTHORIZED", false)
                }
            }
            404 => ("PIN_NOT_FOUND", false),
            429 => ("RATE_LIMITED", true),
            502 | 503 => ("SERVICE_UNAVAILABLE", true),
            504 => ("TIMEOUT", true),
            _ => ("PAIRED_HOST_UNAVAILABLE", true),
        }
    };

    let message = if let Some(msg) = raw_message {
        sanitize_error_text(truncate_utf8_boundary(msg.trim(), 512))
    } else {
        match code {
            "PIN_NOT_FOUND" => "The pairing PIN was not found or is invalid".into(),
            "RATE_LIMITED" => "Pairing rate limited, please wait and retry".into(),
            "SERVICE_UNAVAILABLE" => "Pairing relay or host service unavailable".into(),
            "UNAUTHORIZED" => "Pairing authorization was rejected".into(),
            "PIN_EXPIRED" => "The pairing PIN has expired".into(),
            "INVALID_PIN" => "Invalid pairing PIN".into(),
            "TIMEOUT" => "The pairing request timed out".into(),
            "TRANSPORT" => "Transport error connecting to relay or host".into(),
            _ => format!("Pairing failed with status {}", status.as_u16()),
        }
    };

    let details = project_safe_details(json_obj.as_ref());

    ServiceError {
        code: code.into(),
        message,
        details: details.map(Box::new),
        retryable: Some(retryable),
    }
}

fn is_retryable_http_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

fn truncate_utf8_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn project_safe_details(json_obj: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    const SAFE_DETAIL_KEYS: [&str; 4] = ["request_id", "reason", "hint", "detail"];
    let obj = json_obj?.as_object()?;
    let mut projected = serde_json::Map::new();
    let sources = [obj.get("details").and_then(|d| d.as_object()), Some(obj)];
    for source in sources.into_iter().flatten() {
        for key in SAFE_DETAIL_KEYS {
            if projected.contains_key(key) {
                continue;
            }
            if let Some(value) = source.get(key).and_then(serde_json::Value::as_str) {
                let sanitized = sanitize_error_text(truncate_utf8_boundary(value.trim(), 512));
                if !sanitized.is_empty() {
                    projected.insert(key.to_string(), serde_json::Value::String(sanitized));
                }
            }
        }
    }
    if projected.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(projected))
    }
}

fn sanitize_error_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut word = String::new();

    let flush_word = |word: &str, result: &mut String| {
        if (word.len() >= 32 && word.chars().all(|c| c.is_ascii_hexdigit()))
            || (word.len() == 6 && word.chars().all(|c| c.is_ascii_digit()))
        {
            result.push_str("[REDACTED]");
        } else {
            result.push_str(word);
        }
    };

    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            word.push(c);
        } else {
            if !word.is_empty() {
                flush_word(&word, &mut result);
                word.clear();
            }
            result.push(c);
        }
    }
    if !word.is_empty() {
        flush_word(&word, &mut result);
    }
    result
}

#[cfg(test)]
#[path = "service_direct_lifecycle_tests.rs"]
mod direct_lifecycle_tests;

#[cfg(test)]
mod inventory_retry_tests {
    use super::*;

    /// A failed inventory load must not be cached: repairing the file out-of-band has to be
    /// visible to the next call, otherwise one stale row disables pairing until a daemon restart.
    #[tokio::test]
    async fn a_repaired_inventory_file_is_read_again() {
        let root = std::env::temp_dir().join(format!(
            "ferryx-inventory-retry-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&root).expect("temp dir");
        let file = root.join("paired-hosts.v1.json");

        // A row claiming a machine grant with no token is rejected by the loader.
        std::fs::write(
            &file,
            br#"{"version":1,"hosts":{"https://relay.example/host/m":{"relayOrigin":"https://relay.example","machineId":"m","displayLabel":"M","grantScope":"machine","deviceToken":null,"generation":"1","authStatus":"paired"}},"generations":{"https://relay.example/host/m":"1"}}"#,
        )
        .expect("seed corrupt inventory");

        let service = PairedHostService::open(root.clone());
        assert!(
            service.run(|_| Ok(())).await.is_err(),
            "a corrupt inventory must fail"
        );

        // Repair it the way an operator would, then read again without restarting anything.
        std::fs::write(&file, br#"{"version":1,"hosts":{},"generations":{}}"#)
            .expect("repair inventory");
        assert!(
            service.run(|store| Ok(store.list().len())).await.is_ok(),
            "a repaired inventory must load on the next call"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn pairing(machine: &str) -> Pairing {
        Pairing {
            relay_origin: "https://relay.example".into(),
            machine_id: machine.into(),
            display_label: format!("Machine {machine}"),
            grant_scope: GrantScope::Machine,
            device_token: format!("fixture-token-{machine}"),
        }
    }

    /// What the daemon saw on Pro: `ferryx-cli cloud` rewrote the file from its own process.
    /// The service adopts the write on its next call, announces it, and an invalid file fences
    /// only until a valid one is written again - no daemon restart in between.
    #[tokio::test]
    async fn an_external_rewrite_is_adopted_and_an_invalid_one_fences_only_until_repaired() {
        let root = tempfile::tempdir().expect("temp dir");
        let file = root.path().join("paired-hosts.v1.json");
        let a = Inventory::open(root.path())
            .unwrap()
            .pair(&pairing("a"))
            .unwrap();
        let mut service = PairedHostService::open(root.path().to_path_buf());
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        service.set_event_sink(Arc::new(move |event| {
            let _ = tx.send(event);
        }));
        let mut authority = service.subscribe_authority();
        assert!(service.available().await);
        assert!(
            events.try_recv().is_err(),
            "the first load is not an external change"
        );

        let mut other = Inventory::open(root.path()).unwrap();
        other.forget(&a.host_id, a.generation).unwrap();
        let b = other.pair(&pairing("b")).unwrap();
        let valid = std::fs::read(&file).unwrap();
        assert_eq!(service.list().await.unwrap(), vec![b.clone()]);
        assert!(
            service.available().await,
            "an adopted change is not a fence"
        );
        assert_eq!(events.try_recv().unwrap().r#type, "reset");
        assert!(events.try_recv().is_err());
        assert!(authority.has_changed().unwrap());
        assert_eq!(
            authority.borrow_and_update().1,
            a.host_id,
            "the forgotten host loses authority"
        );

        std::fs::write(&file, b"{not json").unwrap();
        assert!(!service.available().await);
        assert_eq!(events.try_recv().unwrap().r#type, "reset");
        assert!(
            !service.available().await,
            "still fenced while the file is invalid"
        );
        assert!(
            service.list_unfenced().await.is_err(),
            "a fenced list is refused, not all-unknown"
        );
        assert!(events.try_recv().is_err(), "a fence is announced once");
        assert_eq!(std::fs::read(&file).unwrap(), b"{not json");

        std::fs::write(&file, &valid).unwrap();
        assert!(service.available().await, "a valid write lifts the fence");
        assert_eq!(events.try_recv().unwrap().r#type, "reset");
        assert_eq!(service.list().await.unwrap(), vec![b.clone()]);
        assert_eq!(service.list_unfenced().await.unwrap(), vec![b]);
    }
}
