use super::*;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer as _, SigningKey};
use ferryx_account::mail_alerts::auth::{
    canonical_signing_string, device_id_from_public_key, VerifiedSignature,
};
use ferryx_account::mail_alerts::host_watch::{expire_host_watchers, HOST_LOSS_SECS};
use ferryx_account::mail_alerts::schedule::{EXPIRY_NOTICE_SECS, PULSE_CHECKIN_WINDOW_SECS};
use ferryx_account::mail_alerts::storage::{
    confirm_device_challenge, create_mailbox, delete_mailbox, register_device_challenge,
    update_mailbox, CreateMailboxInput, PushPlatform, UpdateMailboxInput,
};
use ferryx_account::mail_alerts::watch::{begin_watch, end_watch};
use ferryx_account::mail_alerts::MailAlertConfig;
use parking_lot::Mutex;

use crate::mail_schedule::{pulse_offset, MailSchedule, PULSE_PERIOD_SECS};
use crate::mail_watch::DeliveryFuture;

const KEY: [u8; 32] = [0x11; 32];
const CAPABILITY: &str = "delivery-capability-of-the-test-computer";
/// The registry's clock in the timed tests.
const T0: u64 = 1_800_000_000;

#[derive(Default)]
struct RecordingPhones(Mutex<Vec<(String, MailSignal)>>);

impl RecordingPhones {
    fn take(&self) -> Vec<(String, MailSignal)> {
        std::mem::take(&mut *self.0.lock())
    }

    fn record(&self, target: String, signal: MailSignal) -> DeliveryFuture {
        self.0.lock().push((target, signal));
        Box::pin(async { Delivery::Delivered })
    }
}

impl Phones for RecordingPhones {
    fn mailbox(&self, handle: String, signal: MailSignal) -> DeliveryFuture {
        self.record(handle, signal)
    }

    fn device_of(&self, handle: String, signal: MailSignal) -> DeliveryFuture {
        self.record(handle, signal)
    }

    fn device(&self, device_id: String, signal: MailSignal) -> DeliveryFuture {
        self.record(device_id, signal)
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    account: Arc<AccountState>,
    phones: Arc<RecordingPhones>,
    key: SigningKey,
    nonce: std::sync::atomic::AtomicU64,
    origin: String,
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
        let phones = Arc::new(RecordingPhones::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = router(MailHosts {
            account: account.clone(),
            phones: Some(phones.clone()),
        });
        tokio::spawn(async move { axum::serve(listener, app).await });
        let fixture = Self {
            dir,
            account,
            phones,
            key: SigningKey::from_bytes(&[5; 32]),
            nonce: Default::default(),
            origin,
        };
        fixture.register(T0);
        fixture
    }

    fn device_id(&self) -> String {
        device_id_from_public_key(&self.key.verifying_key().to_bytes())
    }

    /// A confirmed device whose last check-in is `at`.
    fn register(&self, at: u64) {
        register_device_challenge(
            self.dir.path(),
            &KEY,
            &self.device_id(),
            &self.key.verifying_key().to_bytes(),
            PushPlatform::Fcm,
            "push-token",
            None,
            "nonce",
            at,
        )
        .unwrap();
        confirm_device_challenge(self.dir.path(), &self.device_id(), "nonce", at).unwrap();
    }

    fn signed(&self) -> VerifiedSignature {
        let n = self.nonce.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        VerifiedSignature {
            public_key: self.key.verifying_key().to_bytes(),
            device_id: self.device_id(),
            timestamp: T0,
            nonce: format!("storage-nonce-{n:08}"),
        }
    }

    fn mailbox(&self, expires_at: Option<u64>) -> String {
        create_mailbox(
            self.dir.path(),
            &self.signed(),
            CreateMailboxInput {
                provider: "imap".into(),
                collapse_id: "9f8e7d6c5b4a39281706f5e4d3c2b1a0".into(),
                gmail_address_hmac: None,
                client_state_hash: None,
                watcher_capability_hash: None,
                provider_subscription_id: None,
                expires_at,
                pulse_flag: false,
            },
            T0,
        )
        .unwrap()
        .mailbox_handle
    }

    fn select_at(&self, handle: &str, now: u64) -> Result<i64, ApiError> {
        let hash: [u8; 32] = Sha256::digest(CAPABILITY.as_bytes()).into();
        register_host_watcher(self.dir.path(), &self.signed(), handle, &hash, now)
    }

    async fn phone(&self, method: reqwest::Method, handle: &str, body: &str) -> (u16, Value) {
        let path = format!("{PHONE_PATH}/{handle}/host-watcher");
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

    /// What the computer sends: its capability and nothing else that authenticates it.
    async fn host(&self, handle: &str, route: &str, capability: &str, body: &str) -> (u16, Value) {
        let answer = reqwest::Client::new()
            .post(format!(
                "{}/api/mail/v1/host-watch/{handle}/{route}",
                self.origin
            ))
            .bearer_auth(capability)
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        (status, answer.json().await.unwrap_or_default())
    }
}

fn select_body() -> String {
    json!({ "capabilityHash": STANDARD.encode(Sha256::digest(CAPABILITY.as_bytes())) }).to_string()
}

fn envelope() -> Value {
    json!({
        "v": 1,
        "grant": "device-1",
        "id": "0b0e6b3e-1111-4222-8333-abcdefabcdef",
        "kind": "new-mail",
        "seq": 1,
        "structural_key": "mail:handle:1",
        "nonce": URL_SAFE_NO_PAD.encode([1u8; 12]),
        "ct": URL_SAFE_NO_PAD.encode([2u8; 48]),
    })
}

fn server_watch(fixture: &Fixture, handle: &str) {
    begin_watch(fixture.dir.path(), &fixture.signed(), handle, T0).unwrap();
}

#[tokio::test]
async fn a_computer_is_selected_only_while_no_server_record_remains() {
    let fixture = Fixture::new().await;
    let handle = fixture.mailbox(None);
    server_watch(&fixture, &handle);
    let (status, body) = fixture
        .phone(reqwest::Method::PUT, &handle, &select_body())
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("SERVER_WATCH_ACTIVE"))
    );

    assert!(end_watch(fixture.dir.path(), &fixture.signed(), &handle, T0).unwrap());
    let (status, body) = fixture
        .phone(reqwest::Method::PUT, &handle, &select_body())
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("WATCH_DELETION_PENDING"))
    );

    let other = fixture.mailbox(None);
    let (status, body) = fixture
        .phone(reqwest::Method::PUT, &other, &select_body())
        .await;
    assert_eq!((status, body["watchState"].as_str()), (200, Some("active")));
    // The server watcher and a capability patch are refused while the computer watches.
    let refused = begin_watch(fixture.dir.path(), &fixture.signed(), &other, T0).unwrap_err();
    assert_eq!(refused.code, "HOST_WATCHER_ACTIVE");
    let refused = update_mailbox(
        fixture.dir.path(),
        &fixture.signed(),
        &other,
        UpdateMailboxInput {
            client_state_hash: None,
            watcher_capability_hash: Some([3; 32]),
            provider_subscription_id: None,
            expires_at: None,
            pulse_flag: None,
        },
        T0,
    )
    .unwrap_err();
    assert_eq!(refused.code, "HOST_WATCHER_ACTIVE");
}

#[tokio::test]
async fn only_sealed_envelopes_reach_the_phone_and_need_no_push_credential() {
    let fixture = Fixture::new().await;
    let handle = fixture.mailbox(None);
    fixture.select_at(&handle, now_secs()).unwrap();

    let sealed = envelope().to_string();
    let (status, _) = fixture.host(&handle, "signal", CAPABILITY, &sealed).await;
    assert_eq!(status, 200);
    let sent = fixture.phones.take();
    assert!(matches!(&sent[..], [(to, MailSignal::SealedEnvelope { .. })] if *to == handle));

    let mut with_subject = envelope();
    with_subject["subject"] = json!("Quarterly numbers");
    let mut address_outside = envelope();
    address_outside["structural_key"] = json!("kim@example.com");
    let mut other_kind = envelope();
    other_kind["kind"] = json!("clear");
    for plain in [
        json!({ "title": "Kim", "body": "Quarterly numbers" }),
        with_subject,
        address_outside,
        other_kind,
    ] {
        let (status, body) = fixture
            .host(&handle, "signal", CAPABILITY, &plain.to_string())
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (400, Some("UNSEALED_REJECTED")),
            "{plain}"
        );
    }
    assert!(fixture.phones.take().is_empty());
}

#[tokio::test]
async fn a_revoked_or_wrong_capability_delivers_nothing() {
    let fixture = Fixture::new().await;
    let handle = fixture.mailbox(None);
    fixture
        .phone(reqwest::Method::PUT, &handle, &select_body())
        .await;
    let (status, _) = fixture.host(&handle, "checkin", CAPABILITY, "").await;
    assert_eq!(status, 204);
    let (status, _) = fixture
        .host(&handle, "checkin", "another-capability", "")
        .await;
    assert_eq!(status, 401);

    let (status, _) = fixture.phone(reqwest::Method::DELETE, &handle, "").await;
    assert_eq!(status, 204);
    for route in ["checkin", "signal"] {
        let (status, body) = fixture
            .host(&handle, route, CAPABILITY, &envelope().to_string())
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (401, Some("HOST_WATCH_REVOKED"))
        );
    }
    assert!(fixture.phones.take().is_empty());
}

#[tokio::test]
async fn a_stranger_cannot_spend_a_mailbox_rate_limit() {
    let fixture = Fixture::new().await;
    let handle = fixture.mailbox(None);
    fixture.select_at(&handle, now_secs()).unwrap();
    // More than the mailbox's 60 per minute.
    for _ in 0..70 {
        let (status, _) = fixture
            .host(&handle, "checkin", "another-capability", "")
            .await;
        assert_eq!(status, 401);
    }
    let (status, _) = fixture.host(&handle, "checkin", CAPABILITY, "").await;
    assert_eq!(status, 204);
}

#[tokio::test]
async fn a_computer_silent_for_45_minutes_is_lost_once_and_resumes() {
    let fixture = Fixture::new().await;
    let handle = fixture.mailbox(None);
    let selected = fixture.select_at(&handle, T0).unwrap();
    let schedule = MailSchedule::new(fixture.account.clone(), fixture.phones.clone(), T0);
    let losses = |sent: Vec<(String, MailSignal)>| {
        sent.into_iter()
            .filter_map(|(_, signal)| match signal {
                MailSignal::SubscriptionAction { action, .. } => Some(action),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    schedule.tick(T0 + HOST_LOSS_SECS - 1).await;
    assert!(losses(fixture.phones.take()).is_empty());
    schedule.tick(T0 + HOST_LOSS_SECS).await;
    assert_eq!(
        losses(fixture.phones.take()),
        [SubscriptionAction::WatcherLost {
            reason: "unreachable".into(),
            state: selected + 1
        }]
    );
    schedule.tick(T0 + HOST_LOSS_SECS + 60).await;
    assert!(losses(fixture.phones.take()).is_empty());
    assert!(
        expire_host_watchers(fixture.dir.path(), T0 + 10 * HOST_LOSS_SECS)
            .unwrap()
            .is_empty()
    );

    let (status, _) = fixture.host(&handle, "checkin", CAPABILITY, "").await;
    assert_eq!(status, 204);
    assert_eq!(
        losses(fixture.phones.take()),
        [SubscriptionAction::Resync {
            reason: "watcher-restored".into(),
            state: selected + 2
        }]
    );
}

#[tokio::test]
async fn every_recent_device_is_pulsed_once_per_period_at_its_own_offset() {
    let fixture = Fixture::new().await;
    let device = fixture.device_id();
    let offset = pulse_offset(&device);
    assert!(offset < PULSE_PERIOD_SECS);
    assert_ne!(offset, pulse_offset("another-device"));
    // The start of a period, then this device's slot inside it.
    let period = (T0 / PULSE_PERIOD_SECS + 1) * PULSE_PERIOD_SECS;
    let due = period + offset;
    let schedule = MailSchedule::new(fixture.account.clone(), fixture.phones.clone(), due - 1);

    schedule.tick(due).await;
    assert_eq!(
        fixture.phones.take(),
        [(device.clone(), MailSignal::RefreshPulse)]
    );
    schedule.tick(due + PULSE_PERIOD_SECS - 1).await;
    assert!(fixture.phones.take().is_empty());
    schedule.tick(due + PULSE_PERIOD_SECS).await;
    assert_eq!(fixture.phones.take().len(), 1);

    let last_day = T0 + PULSE_CHECKIN_WINDOW_SECS;
    let schedule = MailSchedule::new(fixture.account.clone(), fixture.phones.clone(), T0);
    schedule.tick(last_day).await;
    assert_eq!(fixture.phones.take().len(), 1);
    schedule.tick(last_day + 1 + PULSE_PERIOD_SECS).await;
    assert!(
        fixture.phones.take().is_empty(),
        "14 days without a check-in"
    );
}

#[tokio::test]
async fn a_lapsing_subscription_is_announced_once_and_again_after_a_renewal() {
    let fixture = Fixture::new().await;
    let expires = T0 + 2 * EXPIRY_NOTICE_SECS;
    let handle = fixture.mailbox(Some(expires));
    fixture.mailbox(Some(expires));
    let schedule = MailSchedule::new(fixture.account.clone(), fixture.phones.clone(), T0);
    let notices = || {
        fixture
            .phones
            .take()
            .into_iter()
            .filter(|(_, signal)| *signal == MailSignal::AttentionNotice)
            .count()
    };

    schedule.tick(expires - EXPIRY_NOTICE_SECS).await;
    assert_eq!(notices(), 0, "24 hours left is not under 24 hours");
    schedule.tick(expires - EXPIRY_NOTICE_SECS + 1).await;
    assert_eq!(notices(), 1, "one notice for the device");
    schedule.tick(expires - EXPIRY_NOTICE_SECS + 120).await;
    assert_eq!(notices(), 0);

    let renewed = expires + 2 * EXPIRY_NOTICE_SECS;
    update_mailbox(
        fixture.dir.path(),
        &fixture.signed(),
        &handle,
        UpdateMailboxInput {
            client_state_hash: None,
            watcher_capability_hash: None,
            provider_subscription_id: None,
            expires_at: Some(renewed),
            pulse_flag: None,
        },
        T0,
    )
    .unwrap();
    schedule.tick(renewed - 60).await;
    assert_eq!(notices(), 1);
}

#[tokio::test]
async fn deleting_a_mailbox_removes_its_computer() {
    let fixture = Fixture::new().await;
    let handle = fixture.mailbox(None);
    fixture.select_at(&handle, now_secs()).unwrap();
    delete_mailbox(fixture.dir.path(), &fixture.signed(), &handle, T0).unwrap();
    let (status, _) = fixture.host(&handle, "checkin", CAPABILITY, "").await;
    assert_eq!(status, 401);
}
