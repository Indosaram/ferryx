use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::{engine::general_purpose::STANDARD, engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signer, SigningKey};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

use super::auth::{
    canonical_signing_string, RateLimiter, HEADER_DEVICE_KEY, HEADER_NONCE, HEADER_SIGNATURE,
    HEADER_TIMESTAMP,
};
use super::crypto::{decrypt_push_token, encrypt_push_token, normalize_gmail_address};
use super::storage::{
    decrypt_device_push_token_for_delivery, list_pending_watcher_deletions, prune_expired_devices,
    set_watch_state, ApnsEnvironment, PushPlatform, CHALLENGE_TTL_SECS,
    DEVICE_INACTIVITY_EXPIRY_SECS, MAX_MAILBOXES_PER_DEVICE,
};
use super::{MailAlertChallengeSender, MailAlertConfig, MailAlertSendError};
use crate::mailer::FileMailer;
use crate::service::{router, AccountState};
use crate::store::now_secs;
use crate::store::store_sqlite::{
    open_sqlite_connection,
    schema::{init_schema, refuse_newer_schema, CURRENT_SCHEMA_VERSION},
    STANDBY_MARKER_FILENAME,
};

const BASE: &str = "/api/account/v1/mail-alerts";
const TOKEN: &str = "apns-secret-device-token-fixture-12345";
const ADDRESS_LOCAL: &str = "fixture.person";
const COLLAPSE_ID: &str = "9f8e7d6c5b4a39281706f5e4d3c2b1a0";

type Sent = (PushPlatform, Option<ApnsEnvironment>, String, String);

#[derive(Default)]
struct FakeSender {
    sent: Mutex<Vec<Sent>>,
    fail_with: Mutex<Option<MailAlertSendError>>,
}

impl MailAlertChallengeSender for FakeSender {
    fn send_challenge<'a>(
        &'a self,
        platform: PushPlatform,
        apns_env: Option<ApnsEnvironment>,
        push_token: &'a str,
        nonce: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MailAlertSendError>> + Send + 'a>> {
        let result = match self.fail_with.lock().clone() {
            Some(error) => Err(error),
            None => {
                self.sent
                    .lock()
                    .push((platform, apns_env, push_token.into(), nonce.into()));
                Ok(())
            }
        };
        Box::pin(async move { result })
    }
}

struct Fixture {
    dir: TempDir,
    state: Arc<AccountState>,
    sender: Arc<FakeSender>,
    app: Router,
    nonces: std::sync::atomic::AtomicU64,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let mailer = Arc::new(FileMailer::with_dir(dir.path().join("mail")));
    let state = Arc::new(AccountState::new(
        dir.path(),
        "https://account.example.test",
        mailer,
    ));
    let sender = Arc::new(FakeSender::default());
    state.mail_alerts.set_config(Some(MailAlertConfig {
        token_encryption_key: [0x11; 32],
        gmail_hmac_key: [0x22; 32],
        google_allowed_audiences: vec!["allowed-client-id.apps.googleusercontent.com".into()],
    }));
    state.mail_alerts.set_sender(Some(sender.clone()));
    let app = router(state.clone());
    Fixture {
        dir,
        state,
        sender,
        app,
        nonces: Default::default(),
    }
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn signed(
    sk: &SigningKey,
    method: &str,
    path: &str,
    body: &str,
    timestamp: u64,
    nonce: &str,
) -> Request<Body> {
    let message = canonical_signing_string(method, path, body.as_bytes(), timestamp, nonce);
    Request::builder()
        .method(method)
        .uri(path)
        .header(
            HEADER_DEVICE_KEY,
            URL_SAFE_NO_PAD.encode(sk.verifying_key().to_bytes()),
        )
        .header(HEADER_TIMESTAMP, timestamp.to_string())
        .header(HEADER_NONCE, nonce)
        .header(
            HEADER_SIGNATURE,
            URL_SAFE_NO_PAD.encode(sk.sign(message.as_bytes()).to_bytes()),
        )
        .body(Body::from(body.to_string()))
        .unwrap()
}

impl Fixture {
    async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call(
        &self,
        sk: &SigningKey,
        method: &str,
        path: &str,
        body: &str,
    ) -> (StatusCode, Value) {
        let n = self
            .nonces
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = format!("{BASE}{path}");
        self.send(signed(
            sk,
            method,
            &path,
            body,
            now_secs(),
            &format!("test-nonce-{n:016}"),
        ))
        .await
    }

    async fn register(&self, sk: &SigningKey, token: &str, apns_env: &str) -> (StatusCode, Value) {
        let body = json!({
            "publicKey": URL_SAFE_NO_PAD.encode(sk.verifying_key().to_bytes()),
            "pushPlatform": "apns",
            "pushToken": token,
            "apnsEnv": apns_env,
        });
        self.send(
            Request::post(format!("{BASE}/register"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    fn last_challenge(&self) -> Sent {
        self.sender.sent.lock().last().cloned().unwrap()
    }

    async fn confirm(&self, sk: &SigningKey, nonce: &str) -> (StatusCode, Value) {
        let body = json!({ "nonce": nonce }).to_string();
        self.call(sk, "POST", "/confirm", &body).await
    }

    /// Registers and confirms; returns the device id.
    async fn device(&self, sk: &SigningKey, token: &str) -> String {
        let (status, body) = self.register(sk, token, "production").await;
        assert_eq!(status, StatusCode::OK);
        let nonce = self.last_challenge().3;
        assert_eq!(self.confirm(sk, &nonce).await.0, StatusCode::OK);
        body["deviceId"].as_str().unwrap().to_string()
    }

    async fn mailbox(&self, sk: &SigningKey, body: Value) -> (StatusCode, Value) {
        self.call(sk, "POST", "/mailboxes", &body.to_string()).await
    }

    fn pending_deletions(&self) -> usize {
        list_pending_watcher_deletions(self.dir.path())
            .unwrap()
            .len()
    }

    fn token_of(&self, device_id: &str) -> Option<String> {
        decrypt_device_push_token_for_delivery(self.dir.path(), &[0x11; 32], device_id)
            .ok()
            .map(|(_, _, token)| token)
    }

    fn assert_nothing_on_disk_contains(&self, needle: &str) {
        for entry in std::fs::read_dir(self.dir.path()).unwrap() {
            let path = entry.unwrap().path();
            if !path.is_file() {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap().to_ascii_lowercase();
            let needle = needle.to_ascii_lowercase();
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "fixture secret found in {}",
                path.display()
            );
        }
    }
}

fn watched_imap() -> Value {
    json!({
        "provider": "imap",
        "collapseId": COLLAPSE_ID,
        "watcherCapabilityHash": STANDARD.encode([0x33u8; 32]),
    })
}

fn vectors() -> Value {
    serde_json::from_str(include_str!("google_test_vectors.json")).unwrap()
}

/// Loopback JWKS endpoint serving the test key.
async fn fake_google(state: &AccountState) -> tokio::task::JoinHandle<()> {
    let jwks = vectors()["jwks"].to_string();
    let app = Router::new().route(
        "/certs",
        axum::routing::get(move || {
            let jwks = jwks.clone();
            async move { ([("cache-control", "public, max-age=3600")], jwks) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/certs", listener.local_addr().unwrap());
    state.mail_alerts.google_keys.set_url(url);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    })
}

#[tokio::test]
async fn challenge_routes_by_apns_environment_and_binds_key_and_nonce() {
    ferryx_remote_core::install_crypto_provider();
    let fx = fixture();
    let (first, second) = (key(1), key(2));

    assert_eq!(
        fx.register(&first, TOKEN, "sandbox").await.0,
        StatusCode::OK
    );
    let sandbox = fx.last_challenge();
    assert_eq!(sandbox.1, Some(ApnsEnvironment::Sandbox));
    let (status, body) = fx.mailbox(&first, watched_imap()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "DEVICE_UNCONFIRMED");

    assert_eq!(
        fx.register(&second, "other-token", "production").await.0,
        StatusCode::OK
    );
    let production = fx.last_challenge();
    assert_eq!(production.1, Some(ApnsEnvironment::Production));

    // Another key cannot use this key's nonce, and a wrong nonce is refused.
    assert_eq!(
        fx.confirm(&first, &production.3).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(fx.confirm(&first, &sandbox.3).await.0, StatusCode::OK);
    assert_eq!(fx.confirm(&first, &sandbox.3).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn an_expired_challenge_cannot_be_confirmed() {
    let fx = fixture();
    let now = 1_700_000_000;
    super::storage::register_device_challenge(
        fx.dir.path(),
        &[0x11; 32],
        "dev-1",
        &[9; 32],
        PushPlatform::Fcm,
        TOKEN,
        None,
        "nonce",
        now,
    )
    .unwrap();
    let error = super::storage::confirm_device_challenge(
        fx.dir.path(),
        "dev-1",
        "nonce",
        now + CHALLENGE_TTL_SECS + 1,
    )
    .unwrap_err();
    assert_eq!(error.code, "CHALLENGE_EXPIRED");
}

#[tokio::test]
async fn a_signed_request_is_accepted_once_even_with_a_future_timestamp() {
    let fx = fixture();
    let sk = key(3);
    fx.device(&sk, TOKEN).await;
    let path = format!("{BASE}/checkin");
    let timestamp = now_secs() + 299;
    let request = || signed(&sk, "POST", &path, "", timestamp, "replayed-nonce-0001");
    assert_eq!(fx.send(request()).await.0, StatusCode::OK);
    assert_eq!(fx.send(request()).await.1["code"], "NONCE_REPLAYED");

    let expires_at: i64 = open_sqlite_connection(fx.dir.path())
        .unwrap()
        .query_row(
            "SELECT expires_at FROM mail_alert_nonces WHERE nonce = 'replayed-nonce-0001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(expires_at as u64, timestamp + 300);
}

#[tokio::test]
async fn a_known_token_replaces_the_old_identity_only_after_confirmation() {
    let fx = fixture();
    let (old, new) = (key(4), key(5));
    let old_id = fx.device(&old, TOKEN).await;
    assert_eq!(
        fx.mailbox(&old, watched_imap()).await.0,
        StatusCode::CREATED
    );

    assert_eq!(
        fx.register(&new, TOKEN, "production").await.0,
        StatusCode::OK
    );
    assert_eq!(fx.token_of(&old_id).as_deref(), Some(TOKEN));
    assert_eq!(fx.pending_deletions(), 0);

    let nonce = fx.last_challenge().3;
    assert_eq!(fx.confirm(&new, &nonce).await.0, StatusCode::OK);
    assert_eq!(fx.token_of(&old_id), None);
    assert_eq!(fx.pending_deletions(), 1);
}

#[tokio::test]
async fn token_rotation_keeps_the_old_token_until_confirmed_and_keeps_mailboxes() {
    let fx = fixture();
    let sk = key(6);
    let id = fx.device(&sk, TOKEN).await;
    fx.mailbox(&sk, watched_imap()).await;

    fx.register(&sk, "rotated-token", "production").await;
    assert_eq!(fx.token_of(&id).as_deref(), Some(TOKEN));
    let nonce = fx.last_challenge().3;
    assert_eq!(fx.confirm(&sk, &nonce).await.0, StatusCode::OK);
    assert_eq!(fx.token_of(&id).as_deref(), Some("rotated-token"));
    let (_, list) = fx.call(&sk, "GET", "/mailboxes", "").await;
    assert_eq!(list["mailboxes"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_gone_push_token_removes_the_device_and_keeps_watcher_deletions() {
    let fx = fixture();
    let sk = key(7);
    let id = fx.device(&sk, TOKEN).await;
    fx.mailbox(&sk, watched_imap()).await;

    *fx.sender.fail_with.lock() = Some(MailAlertSendError::PushTokenGone);
    let (status, body) = fx.register(&sk, TOKEN, "production").await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body["code"], "PUSH_TOKEN_GONE");
    assert_eq!(fx.token_of(&id), None);
    assert_eq!(fx.pending_deletions(), 1);
}

#[tokio::test]
async fn another_device_cannot_read_change_or_claim_a_mailbox() {
    let fx = fixture();
    let (owner, other) = (key(8), key(9));
    fx.device(&owner, TOKEN).await;
    fx.device(&other, "other-token").await;
    let (_, created) = fx.mailbox(&owner, watched_imap()).await;
    let path = format!("/mailboxes/{}", created["mailboxHandle"].as_str().unwrap());

    let (_, list) = fx.call(&other, "GET", "/mailboxes", "").await;
    assert_eq!(list["mailboxes"], json!([]));
    let patch = json!({ "pulseFlag": true }).to_string();
    assert_eq!(
        fx.call(&other, "PATCH", &path, &patch).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fx.call(&other, "DELETE", &path, "").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fx.call(&owner, "PATCH", &path, &patch).await.1["pulseFlag"],
        true
    );
}

#[tokio::test]
async fn mailbox_and_device_deletion_leave_pending_watcher_deletions() {
    let fx = fixture();
    let sk = key(10);
    fx.device(&sk, TOKEN).await;
    let (_, created) = fx.mailbox(&sk, watched_imap()).await;
    fx.mailbox(&sk, watched_imap()).await;
    let handle = created["mailboxHandle"].as_str().unwrap();

    assert_eq!(
        set_watch_state(fx.dir.path(), handle, "active", now_secs()).unwrap(),
        1
    );
    assert_eq!(
        set_watch_state(fx.dir.path(), handle, "disabled", now_secs()).unwrap(),
        2
    );

    let (_, answer) = fx.call(&sk, "POST", "/checkin", "").await;
    assert_eq!(answer["mailboxes"][0]["mailboxHandle"], handle);
    assert_eq!(answer["mailboxes"][0]["watchState"], "disabled");
    assert_eq!(answer["mailboxes"][0]["watchStateNum"], 2);
    assert_eq!(answer["mailboxes"][1]["watchState"], Value::Null);
    assert_eq!(answer["mailboxes"][1]["watchStateNum"], 0);

    let path = format!("/mailboxes/{handle}");
    assert_eq!(
        fx.call(&sk, "DELETE", &path, "").await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        fx.call(&sk, "DELETE", &path, "").await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(fx.pending_deletions(), 1);
    assert_eq!(
        fx.call(&sk, "DELETE", "/device", "").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(fx.pending_deletions(), 2);
}

#[tokio::test]
async fn the_phone_chooses_an_opaque_collapse_id() {
    let fx = fixture();
    let sk = key(16);
    let id = fx.device(&sk, TOKEN).await;
    let (status, _) = fx.mailbox(&sk, json!({ "provider": "imap" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for bad in [
        "short",
        "fixture.person@gmail.com-000000000000",
        &"a".repeat(65),
    ] {
        let (status, body) = fx
            .mailbox(&sk, json!({ "provider": "imap", "collapseId": bad }))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(body["code"], "INVALID_COLLAPSE_ID", "{bad}");
    }

    let (status, created) = fx.mailbox(&sk, watched_imap()).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["collapseId"], COLLAPSE_ID);
    assert_eq!(
        super::storage::mailbox_delivery_target(
            fx.dir.path(),
            created["mailboxHandle"].as_str().unwrap()
        )
        .unwrap(),
        (id, Some(COLLAPSE_ID.to_string()))
    );
}

#[tokio::test]
async fn limits_and_expiry_are_enforced() {
    let fx = fixture();
    let sk = key(11);
    let id = fx.device(&sk, TOKEN).await;
    for _ in 0..MAX_MAILBOXES_PER_DEVICE {
        assert_eq!(fx.mailbox(&sk, watched_imap()).await.0, StatusCode::CREATED);
    }
    assert_eq!(
        fx.mailbox(&sk, watched_imap()).await.1["code"],
        "MAILBOX_LIMIT_EXCEEDED"
    );

    let later = now_secs() + DEVICE_INACTIVITY_EXPIRY_SECS + 60;
    assert_eq!(prune_expired_devices(fx.dir.path(), later).unwrap(), 1);
    assert_eq!(fx.token_of(&id), None);
    assert_eq!(fx.pending_deletions(), MAX_MAILBOXES_PER_DEVICE);

    let status = loop_until_limited(&fx).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

/// The per-address budget is 120 a minute; unparseable registrations still count.
async fn loop_until_limited(fx: &Fixture) -> StatusCode {
    let mut status = StatusCode::OK;
    for _ in 0..121 {
        let request = Request::post(format!("{BASE}/register"))
            .body(Body::from("{"))
            .unwrap();
        status = fx.send(request).await.0;
    }
    status
}

#[test]
fn rate_limiter_enforces_device_limit() {
    let limiter = RateLimiter::new(Duration::from_secs(60), 10, 2);
    assert!(limiter.check_device("d1").is_ok());
    assert!(limiter.check_device("d1").is_ok());
    assert!(limiter.check_device("d1").is_err());
    assert!(limiter.check_device("d2").is_ok());
}

#[test]
fn an_ipv6_network_has_one_budget_and_cannot_fill_the_table() {
    let limiter = RateLimiter::new(Duration::from_secs(60), 2, 2);
    let address = |n: u32| format!("2001:db8:0:1::{n:x}");
    let refused = (0..20_000)
        .filter(|n| limiter.check_ip("phone", &address(*n)).is_err())
        .count();
    assert_eq!(refused, 19_998);
    for (scope, ip) in [
        ("host", "2001:db8:0:1::1"),
        ("phone", "2001:db8:0:2::1"),
        ("phone", "198.51.100.7"),
        // How a dual-stack socket names IPv4 clients: the same one again, then another one.
        ("phone", "::ffff:198.51.100.7"),
        ("phone", "::ffff:203.0.113.9"),
    ] {
        assert!(limiter.check_ip(scope, ip).is_ok(), "{scope} {ip}");
    }
    assert!(limiter.check_ip("phone", "198.51.100.7").is_err());
}

#[tokio::test]
async fn gmail_registration_checks_the_google_token() {
    ferryx_remote_core::install_crypto_provider();
    let fx = fixture();
    let google = fake_google(&fx.state).await;
    let sk = key(12);
    fx.device(&sk, TOKEN).await;
    let tokens = vectors();
    let gmail = |name: &str| {
        json!({
            "provider": "gmail",
            "collapseId": COLLAPSE_ID,
            "googleIdToken": tokens[name],
        })
    };

    for (name, code) in [
        ("wrongAudience", "INVALID_GOOGLE_AUDIENCE"),
        ("unverifiedEmail", "GOOGLE_EMAIL_UNVERIFIED"),
        ("missingEmail", "INVALID_GOOGLE_TOKEN"),
        ("expired", "INVALID_GOOGLE_TOKEN"),
        ("wrongIssuer", "INVALID_GOOGLE_TOKEN"),
    ] {
        let (status, body) = fx.mailbox(&sk, gmail(name)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}");
        assert_eq!(body["code"], code, "{name}");
    }
    let (status, body) = fx.mailbox(&sk, gmail("valid")).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(!body.to_string().to_ascii_lowercase().contains("person"));

    let stored: Vec<u8> = open_sqlite_connection(fx.dir.path())
        .unwrap()
        .query_row(
            "SELECT gmail_address_hmac FROM mail_alert_mailboxes",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stored,
        super::crypto::hmac_gmail_address(&[0x22; 32], "fixtureperson@gmail.com")
    );
    google.abort();
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn database_logs_and_errors_hold_no_address_or_token() {
    ferryx_remote_core::install_crypto_provider();
    let logs = Captured::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let fx = fixture();
    let google = fake_google(&fx.state).await;
    let sk = key(13);
    fx.device(&sk, TOKEN).await;
    let id_token = vectors()["valid"].as_str().unwrap().to_string();
    let gmail =
        json!({ "provider": "gmail", "collapseId": COLLAPSE_ID, "googleIdToken": id_token });
    assert_eq!(fx.mailbox(&sk, gmail).await.0, StatusCode::CREATED);

    let bad_type = json!({ "provider": "imap", "collapseId": COLLAPSE_ID, "expiresAt": TOKEN });
    let (status, error) = fx.mailbox(&sk, bad_type).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!error.to_string().contains(TOKEN));
    let address_as_id = json!({
        "provider": "imap",
        "collapseId": COLLAPSE_ID,
        "providerSubscriptionId": "fixture.person@gmail.com",
    });
    assert_eq!(
        fx.mailbox(&sk, address_as_id).await.0,
        StatusCode::BAD_REQUEST
    );

    let logged = String::from_utf8_lossy(&logs.0.lock()).to_ascii_lowercase();
    for secret in [TOKEN, ADDRESS_LOCAL, id_token.as_str()] {
        assert!(!logged.contains(&secret.to_ascii_lowercase()));
        fx.assert_nothing_on_disk_contains(secret);
    }
    fx.assert_nothing_on_disk_contains("fixtureperson");
    google.abort();
}

#[tokio::test]
async fn missing_configuration_or_sender_is_typed_unavailable() {
    let fx = fixture();
    fx.state.mail_alerts.set_sender(None);
    let (status, body) = fx.register(&key(14), TOKEN, "sandbox").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "MAIL_ALERT_UNAVAILABLE");

    fx.state.mail_alerts.set_config(None);
    let (status, body) = fx.call(&key(14), "GET", "/mailboxes", "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "MAIL_ALERT_UNAVAILABLE");
}

#[tokio::test]
async fn a_standby_refuses_mail_alert_writes() {
    let fx = fixture();
    let sk = key(15);
    fx.device(&sk, TOKEN).await;
    std::fs::write(fx.dir.path().join(STANDBY_MARKER_FILENAME), b"").unwrap();

    let (_, body) = fx.register(&sk, TOKEN, "production").await;
    assert_eq!(body["code"], "ACCOUNT_STORE_READ_ONLY");
    // Listing records a replay nonce, so it is a write too.
    let (status, body) = fx.call(&sk, "GET", "/mailboxes", "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "ACCOUNT_STORE_READ_ONLY");
}

#[test]
fn v12_to_v13_migration_skips_standby_and_older_binaries_refuse() {
    let fx = fixture();
    let mut conn = open_sqlite_connection(fx.dir.path()).unwrap();
    conn.execute_batch(
        "DROP TABLE mail_alert_nonces;
         DROP TABLE mail_alert_mailboxes;
         DROP TABLE mail_alert_challenges;
         DROP TABLE mail_alert_devices;
         DROP TABLE mail_alert_pending_watcher_deletions;
         PRAGMA user_version = 12;",
    )
    .unwrap();
    let version = |conn: &rusqlite::Connection| -> u32 {
        conn.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    };

    init_schema(&mut conn, true).unwrap();
    assert_eq!(version(&conn), 12);
    init_schema(&mut conn, false).unwrap();
    assert_eq!(version(&conn), CURRENT_SCHEMA_VERSION);
    assert_eq!(CURRENT_SCHEMA_VERSION, 16);
    assert!(refuse_newer_schema(CURRENT_SCHEMA_VERSION + 1).is_err());
}

#[test]
fn push_token_encryption_roundtrip_and_gmail_normalization() {
    let key = [0x55u8; 32];
    let sealed = encrypt_push_token(&key, b"fcm-token-xyz");
    assert_eq!(decrypt_push_token(&key, &sealed).unwrap(), b"fcm-token-xyz");
    assert!(decrypt_push_token(&[0x56; 32], &sealed).is_err());
    assert_eq!(
        normalize_gmail_address("  J.Doe+work@GoogleMail.com "),
        Some("jdoe@gmail.com".to_string())
    );
}

#[test]
fn shared_signed_request_vector_matches() {
    let parsed: Value = serde_json::from_str(include_str!("signed_request_vectors.json")).unwrap();
    let vector = &parsed["vectors"][0];
    let computed = canonical_signing_string(
        vector["method"].as_str().unwrap(),
        vector["path"].as_str().unwrap(),
        vector["body"].as_str().unwrap().as_bytes(),
        vector["timestamp"].as_u64().unwrap(),
        vector["nonce"].as_str().unwrap(),
    );
    assert_eq!(computed, vector["canonicalSigningString"].as_str().unwrap());
}

/// The signatures are the phone's (`mobile/src-tauri/src/mail/alerts`); Ed25519 is deterministic.
#[test]
fn signatures_of_the_phone_vectors_verify() {
    let parsed: Value = serde_json::from_str(include_str!("signed_request_vectors.json")).unwrap();
    let public_key = parsed["signingKey"]["publicKey"].as_str().unwrap();
    for vector in parsed["vectors"].as_array().unwrap() {
        let text = |name: &str| vector[name].as_str().unwrap();
        let timestamp = vector["timestamp"].as_u64().unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(HEADER_DEVICE_KEY, public_key.parse().unwrap());
        headers.insert(HEADER_TIMESTAMP, timestamp.to_string().parse().unwrap());
        headers.insert(HEADER_NONCE, text("nonce").parse().unwrap());
        headers.insert(HEADER_SIGNATURE, text("signature").parse().unwrap());
        let verified = super::auth::verify_signed_request(
            &headers,
            text("method"),
            text("path"),
            text("body").as_bytes(),
            timestamp,
        );
        assert!(verified.is_ok(), "{}", vector["name"]);
    }
}
