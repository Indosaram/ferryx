use super::*;

use axum::routing::post as post_route;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ed25519_dalek::{Signer as _, SigningKey};
use ferryx_account::mail_alerts::auth::{
    canonical_signing_string, device_id_from_public_key, VerifiedSignature,
};
use ferryx_account::mail_alerts::storage::{
    confirm_device_challenge, create_mailbox, delete_device, delete_gone_push_token,
    delete_mailbox, prune_expired_devices, register_device_challenge, CreateMailboxInput,
    PushPlatform, DEVICE_INACTIVITY_EXPIRY_SECS,
};
use ferryx_account::mail_alerts::MailAlertConfig;

const KEY: [u8; 32] = [0x11; 32];
const TOKEN: &str = "internal-token-of-at-least-32-characters";
const BLOB: &str = "c2VhbGVkLWNyZWRlbnRpYWwtbWFya2Vy";

#[derive(Default)]
struct RecordingPhones(Mutex<Vec<(&'static str, MailSignal)>>);

impl Phones for RecordingPhones {
    fn device(&self, _device: String, signal: MailSignal) -> DeliveryFuture {
        self.0.lock().push(("device", signal));
        Box::pin(async { Delivery::Delivered })
    }

    fn mailbox(&self, _handle: String, signal: MailSignal) -> DeliveryFuture {
        self.0.lock().push(("mailbox", signal));
        Box::pin(async { Delivery::Delivered })
    }

    fn device_of(&self, _handle: String, signal: MailSignal) -> DeliveryFuture {
        self.0.lock().push(("device", signal));
        Box::pin(async { Delivery::Delivered })
    }
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    origin
}

struct Fixture {
    dir: tempfile::TempDir,
    account: Arc<AccountState>,
    phones: Arc<RecordingPhones>,
    forwarded: Arc<Mutex<Vec<Value>>>,
    watch: Arc<MailWatch>,
    watcher_url: String,
    origin: String,
    key: SigningKey,
    nonce: std::sync::atomic::AtomicU64,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mailer = Arc::new(ferryx_account::mailer::FileMailer::with_dir(
            dir.path().join("mail"),
        ));
        let account = Arc::new(AccountState::new(
            dir.path(),
            "https://account.example.test",
            mailer,
        ));
        account.mail_alerts.set_config(Some(MailAlertConfig {
            token_encryption_key: KEY,
            gmail_hmac_key: [0x22; 32],
            google_allowed_audiences: Vec::new(),
        }));
        let forwarded: Arc<Mutex<Vec<Value>>> = Arc::default();
        let seen = forwarded.clone();
        let watcher_url = serve(Router::new().route(
            "/v1/watches",
            post_route(move |Json(body): Json<Value>| {
                seen.lock().push(body);
                async { Json(json!({})) }
            }),
        ))
        .await;
        let phones = Arc::new(RecordingPhones::default());
        let watch = MailWatch::new(
            account.clone(),
            Some(phones.clone()),
            Some(Watcher::new(&watcher_url, TOKEN.into()).unwrap()),
            now_secs(),
        );
        let origin = serve(router(watch.clone())).await;
        let fixture = Self {
            dir,
            account,
            phones,
            forwarded,
            watch,
            watcher_url,
            origin,
            key: SigningKey::from_bytes(&[5; 32]),
            nonce: Default::default(),
        };
        fixture.register_device("push-token");
        fixture
    }

    fn device_id(&self) -> String {
        device_id_from_public_key(&self.key.verifying_key().to_bytes())
    }

    fn register_device(&self, token: &str) {
        let now = now_secs();
        let key = self.key.verifying_key().to_bytes();
        register_device_challenge(
            self.dir.path(),
            &KEY,
            &self.device_id(),
            &key,
            PushPlatform::Fcm,
            token,
            None,
            "nonce",
            now,
        )
        .unwrap();
        confirm_device_challenge(self.dir.path(), &self.device_id(), "nonce", now).unwrap();
    }

    fn signed(&self) -> VerifiedSignature {
        let n = self.nonce.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        VerifiedSignature {
            public_key: self.key.verifying_key().to_bytes(),
            device_id: self.device_id(),
            timestamp: now_secs(),
            nonce: format!("storage-nonce-{n:08}"),
        }
    }

    fn mailbox(&self, provider: &str) -> String {
        create_mailbox(
            self.dir.path(),
            &self.signed(),
            CreateMailboxInput {
                provider: provider.into(),
                collapse_id: "9f8e7d6c5b4a39281706f5e4d3c2b1a0".into(),
                gmail_address_hmac: None,
                client_state_hash: None,
                watcher_capability_hash: None,
                provider_subscription_id: None,
                expires_at: None,
                pulse_flag: false,
            },
            now_secs(),
        )
        .unwrap()
        .mailbox_handle
    }

    async fn phone(&self, method: reqwest::Method, handle: &str, body: &str) -> (u16, Value) {
        let path = format!("{PHONE_PATH}/{handle}/watch");
        let n = self.nonce.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let nonce = format!("request-nonce-{n:08}");
        let now = now_secs();
        let message =
            canonical_signing_string(method.as_str(), &path, body.as_bytes(), now, &nonce);
        let answer = reqwest::Client::new()
            .request(method, format!("{}{path}", self.origin))
            .header(
                "x-ferryx-device-key",
                URL_SAFE_NO_PAD.encode(self.key.verifying_key().to_bytes()),
            )
            .header("x-ferryx-timestamp", now.to_string())
            .header("x-ferryx-nonce", nonce)
            .header(
                "x-ferryx-signature",
                URL_SAFE_NO_PAD.encode(self.key.sign(message.as_bytes()).to_bytes()),
            )
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        (status, answer.json().await.unwrap_or_default())
    }

    async fn upload(&self, handle: &str) -> (u16, Value) {
        let body = json!({ "ciphertext": BLOB }).to_string();
        self.phone(reqwest::Method::PUT, handle, &body).await
    }

    async fn internal(&self, origin: &str, path: &str, body: Value) -> (u16, Value) {
        let answer = reqwest::Client::new()
            .post(format!(
                "{origin}/api/account/v1/mail-alerts/watcher/{path}"
            ))
            .bearer_auth(TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        (status, answer.json().await.unwrap_or_default())
    }

    async fn pending(&self, acked: Value) -> Vec<Value> {
        let (status, answer) = self
            .internal(&self.origin, "sync", json!({ "ackedDeletions": acked }))
            .await;
        assert_eq!(status, 200, "{answer}");
        answer["deletions"].as_array().unwrap().clone()
    }
}

fn files_contain(dir: &std::path::Path, needle: &[u8]) -> bool {
    std::fs::read_dir(dir).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_contain(&path, needle)
        } else {
            std::fs::read(path)
                .unwrap()
                .windows(needle.len())
                .any(|w| w == needle)
        }
    })
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn the_sealed_blob_is_forwarded_and_never_stored_or_logged() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    // The current-thread test runtime runs the server on this thread too.
    let _logging = tracing::subscriber::set_default(subscriber);
    let fx = Fixture::new().await;
    let handle = fx.mailbox("imap");

    let (status, answer) = fx.upload(&handle).await;
    assert_eq!((status, answer["watchStateNum"].as_i64()), (200, Some(1)));
    let forwarded = fx.forwarded.lock().clone();
    assert_eq!(forwarded[0]["envelope"]["ciphertext"], BLOB);
    assert_eq!(forwarded[0]["deviceId"], fx.device_id());
    assert_eq!(forwarded[0]["mailboxHandle"], handle);
    assert!(!files_contain(fx.dir.path(), BLOB.as_bytes()));
    assert!(!String::from_utf8_lossy(&log.0.lock()).contains(BLOB));
}

#[tokio::test]
async fn only_the_owner_uploads_and_only_for_imap_or_pop3() {
    let fx = Fixture::new().await;
    let gmail = fx.mailbox("gmail");
    assert_eq!(fx.upload(&gmail).await.0, 422);
    assert_eq!(fx.upload("unknown").await.0, 404);
    let unsigned = reqwest::Client::new()
        .put(format!("{}{PHONE_PATH}/{gmail}/watch", fx.origin))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(unsigned.status().as_u16(), 401);
    let stranger = reqwest::Client::new()
        .post(format!(
            "{}/api/account/v1/mail-alerts/watcher/sync",
            fx.origin
        ))
        .bearer_auth("wrong")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(stranger.status().as_u16(), 401);
    assert!(fx.forwarded.lock().is_empty());
}

#[tokio::test]
async fn turning_fast_alerts_off_deletes_only_the_watch_and_stays_pending_until_acknowledged() {
    let fx = Fixture::new().await;
    let handle = fx.mailbox("pop3");
    assert_eq!(fx.upload(&handle).await.0, 200);
    let delete = reqwest::Method::DELETE;
    assert_eq!(fx.phone(delete.clone(), &handle, "").await.0, 202);
    // The answer to the first heartbeat is lost: the deletion is offered again.
    let first = fx.pending(json!([])).await;
    let again = fx.pending(json!([])).await;
    assert_eq!(first, again);
    assert_eq!(first[0]["mailboxHandle"], handle);
    assert_eq!(fx.upload(&handle).await.0, 409);

    // A restarted relay still has it.
    let restarted = MailWatch::new(
        fx.account.clone(),
        None,
        Some(Watcher::new(&fx.watcher_url, TOKEN.into()).unwrap()),
        now_secs(),
    );
    let origin = serve(router(restarted)).await;
    let (_, answer) = fx.internal(&origin, "sync", json!({})).await;
    assert_eq!(answer["deletions"], json!(first));

    assert!(fx.pending(json!([first[0]["deletionId"]])).await.is_empty());
    assert_eq!(fx.phone(delete, &handle, "").await.0, 204);
    // The mailbox itself survived.
    assert_eq!(fx.upload(&handle).await.0, 200);
}

#[tokio::test]
async fn every_registry_deletion_reaches_the_watcher() {
    let fx = Fixture::new().await;
    let watched = |fx: &Fixture| fx.mailbox("imap");

    let removed = watched(&fx);
    fx.upload(&removed).await;
    assert!(delete_mailbox(fx.dir.path(), &fx.signed(), &removed, now_secs()).unwrap());

    fx.upload(&watched(&fx)).await;
    delete_device(fx.dir.path(), &fx.signed(), now_secs()).unwrap();

    fx.register_device("gone-token");
    fx.upload(&watched(&fx)).await;
    delete_gone_push_token(
        fx.dir.path(),
        &KEY,
        PushPlatform::Fcm,
        "gone-token",
        now_secs(),
    )
    .unwrap();

    fx.register_device("idle-token");
    fx.upload(&watched(&fx)).await;
    prune_expired_devices(
        fx.dir.path(),
        now_secs() + DEVICE_INACTIVITY_EXPIRY_SECS + 1,
    )
    .unwrap();

    let pending = fx.pending(json!([])).await;
    assert_eq!(pending.len(), 4);
    let ids: Vec<&Value> = pending.iter().map(|d| &d["deletionId"]).collect();
    assert!(fx.pending(json!(ids)).await.is_empty());
}

#[tokio::test]
async fn a_long_list_of_deletions_is_served_in_parts() {
    let fx = Fixture::new().await;
    rusqlite::Connection::open(fx.dir.path().join("account-store.sqlite3"))
        .unwrap()
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 501)
             INSERT INTO mail_alert_pending_watcher_deletions
                 (deletion_id, mailbox_handle, watcher_capability_hash, created_at)
             SELECT printf('%032x', i), 'm' || i, randomblob(32), i FROM n;",
        )
        .unwrap();
    let first = fx.pending(json!([])).await;
    assert_eq!(first.len(), 500);
    let ids: Vec<&Value> = first.iter().map(|d| &d["deletionId"]).collect();
    let rest = fx.pending(json!(ids)).await;
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0]["mailboxHandle"], "m501");
}

fn action(signal: &MailSignal) -> Option<&SubscriptionAction> {
    match signal {
        MailSignal::SubscriptionAction { action, .. } => Some(action),
        _ => None,
    }
}

#[tokio::test]
async fn state_changes_are_signalled_with_an_increasing_number() {
    let fx = Fixture::new().await;
    let handle = fx.mailbox("imap");
    fx.upload(&handle).await;
    let report = |state: &str| json!({ "mailboxHandle": handle, "state": state });

    for (state, number, attention) in [
        ("unreachable", 2, false),
        ("login-rejected", 3, true),
        ("provider-refused", 4, true),
        ("disabled", 5, true),
        ("missing", 6, false),
    ] {
        fx.phones.0.lock().clear();
        assert_eq!(fx.internal(&fx.origin, "state", report(state)).await.0, 200);
        let sent = fx.phones.0.lock().clone();
        assert_eq!(
            action(&sent[0].1),
            Some(&SubscriptionAction::WatcherLost {
                reason: state.into(),
                state: number
            })
        );
        assert_eq!(sent.len() == 2, attention, "{state}");
    }
    fx.phones.0.lock().clear();
    fx.internal(&fx.origin, "state", report("active")).await;
    assert_eq!(
        action(&fx.phones.0.lock()[0].1),
        Some(&SubscriptionAction::Resync {
            reason: "watcher-restored".into(),
            state: 7
        })
    );
}

#[tokio::test]
async fn a_silent_watcher_is_unreachable_after_fifteen_minutes() {
    let fx = Fixture::new().await;
    let handle = fx.mailbox("imap");
    fx.upload(&handle).await;
    let now = now_secs();
    fx.watch
        .check_heartbeat(now + HEARTBEAT_LOSS_SECS - 60)
        .await;
    assert!(fx.phones.0.lock().is_empty());
    fx.watch
        .check_heartbeat(now + HEARTBEAT_LOSS_SECS + 60)
        .await;
    fx.watch
        .check_heartbeat(now + HEARTBEAT_LOSS_SECS + 120)
        .await;
    assert_eq!(fx.phones.0.lock().len(), 1);

    let (_, answer) = fx.internal(&fx.origin, "sync", json!({})).await;
    assert_eq!(answer["checkins"][0]["watchState"], "unreachable");
    let report = json!({ "mailboxHandle": handle, "state": "active" });
    assert_eq!(fx.internal(&fx.origin, "state", report).await.0, 200);
    assert!(matches!(
        action(&fx.phones.0.lock()[1].1),
        Some(SubscriptionAction::Resync { state: 3, .. })
    ));
}

#[tokio::test]
async fn an_arrival_is_answered_only_when_the_push_provider_accepted_it() {
    let fx = Fixture::new().await;
    let body = json!({ "mailboxHandle": "m1" });
    assert_eq!(fx.internal(&fx.origin, "signal", body.clone()).await.0, 200);
    assert_eq!(
        fx.phones.0.lock()[0].1,
        MailSignal::WatchedArrived {
            mailbox: "m1".into()
        }
    );
    let silent = MailWatch::new(
        fx.account.clone(),
        None,
        Some(Watcher::new(&fx.watcher_url, TOKEN.into()).unwrap()),
        now_secs(),
    );
    let origin = serve(router(silent)).await;
    assert_eq!(fx.internal(&origin, "signal", body).await.0, 503);
}

#[tokio::test]
async fn a_mailbox_deleted_while_its_upload_is_forwarded_is_deleted_again() {
    let mut fx = Fixture::new().await;
    let handle = fx.mailbox("imap");
    let signed = Arc::new(fx.signed());
    let (dir, deleted) = (fx.dir.path().to_path_buf(), handle.clone());
    let slow_watcher = serve(Router::new().route(
        "/v1/watches",
        post_route(move || {
            delete_mailbox(&dir, &signed, &deleted, now_secs()).unwrap();
            async { Json(json!({})) }
        }),
    ))
    .await;
    let watch = MailWatch::new(
        fx.account.clone(),
        None,
        Some(Watcher::new(&slow_watcher, TOKEN.into()).unwrap()),
        now_secs(),
    );
    fx.origin = serve(router(watch)).await;
    assert_eq!(fx.upload(&handle).await.0, 404);
    // One from the deletion itself and one for the record the watcher stored afterwards.
    let pending = fx.pending(json!([])).await;
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|d| d["mailboxHandle"] == handle));
}
