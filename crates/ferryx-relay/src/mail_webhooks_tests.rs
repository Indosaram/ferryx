use super::*;
use ferryx_account::mail_alerts::auth::VerifiedSignature;
use ferryx_account::mail_alerts::storage::{
    confirm_device_challenge, create_mailbox, register_device_challenge, CreateMailboxInput,
    PushPlatform,
};
use ferryx_account::mail_alerts::MailAlertConfig;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Notify};

const KEY: [u8; 32] = [0x11; 32];
const HMAC_KEY: [u8; 32] = [0x22; 32];

/// A window ends only when the test releases it.
#[derive(Default)]
struct ManualClock {
    open: Mutex<Vec<oneshot::Sender<()>>>,
    opened: Notify,
}

impl CoalesceClock for ManualClock {
    fn wait(&self, duration: Duration) -> BoxFuture {
        assert_eq!(duration, Duration::from_secs(10));
        let (release, released) = oneshot::channel();
        self.open.lock().unwrap().push(release);
        self.opened.notify_one();
        Box::pin(async move {
            released.await.expect("released by the test");
        })
    }
}

impl ManualClock {
    /// Ends every open window and returns how many there were.
    fn release(&self) -> usize {
        let open: Vec<_> = self.open.lock().unwrap().drain(..).collect();
        let count = open.len();
        for window in open {
            window.send(()).expect("the window is waiting");
        }
        count
    }
}

struct Sink {
    sent: mpsc::UnboundedSender<(String, MailSignal)>,
    /// Every send waits for it, so a test that holds it is a provider outage.
    provider: Arc<tokio::sync::Mutex<()>>,
}

impl SignalSink for Sink {
    fn signal(&self, mailbox: String, signal: MailSignal) -> BoxFuture {
        self.sent.send((mailbox, signal)).expect("test receiver");
        let provider = Arc::clone(&self.provider);
        Box::pin(async move { drop(provider.lock().await) })
    }
}

struct Relay {
    _dir: tempfile::TempDir,
    data: std::path::PathBuf,
    url: String,
    clock: Arc<ManualClock>,
    sent: mpsc::UnboundedReceiver<(String, MailSignal)>,
    provider: Arc<tokio::sync::Mutex<()>>,
}

fn vectors() -> Value {
    serde_json::from_str(include_str!("mail_webhooks_vectors.json")).expect("vectors")
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    url
}

async fn relay(pubsub: Option<PubsubConfig>) -> Relay {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    let mailer = Arc::new(ferryx_account::mailer::FileMailer::with_dir(
        data.join("mail"),
    ));
    let account = Arc::new(AccountState::new(
        &data,
        "https://account.example.test",
        mailer,
    ));
    account.mail_alerts.set_config(Some(MailAlertConfig {
        token_encryption_key: KEY,
        gmail_hmac_key: HMAC_KEY,
        google_allowed_audiences: Vec::new(),
    }));
    let jwks = vectors()["jwks"].clone();
    let keys = serve(Router::new().route(
        "/certs",
        axum::routing::get(move || async move { axum::Json(jwks) }),
    ))
    .await;
    account
        .mail_alerts
        .google_keys
        .set_url(format!("{keys}/certs"));
    let clock = Arc::new(ManualClock::default());
    let (sender, sent) = mpsc::unbounded_channel();
    let provider = Arc::new(tokio::sync::Mutex::new(()));
    let sink = Arc::new(Sink {
        sent: sender,
        provider: provider.clone(),
    });
    let webhooks = Webhooks::new(account, Some(sink), clock.clone(), pubsub);
    let url = serve(routes(webhooks)).await;
    Relay {
        _dir: dir,
        data,
        url,
        clock,
        sent,
        provider,
    }
}

fn pubsub() -> Option<PubsubConfig> {
    Some(PubsubConfig {
        audience: "https://relay.test/pubsub".into(),
        service_account: "push@test-project.iam.gserviceaccount.com".into(),
        subscription: "projects/test-project/subscriptions/test".into(),
    })
}

fn mailbox(relay: &Relay, device: u8, provider: &str) -> String {
    let now = now_secs();
    let id = format!("dev-{device}");
    register_device_challenge(
        &relay.data,
        &KEY,
        &id,
        &[device; 32],
        PushPlatform::Fcm,
        &format!("token-{device}"),
        None,
        "nonce",
        now,
    )
    .unwrap();
    confirm_device_challenge(&relay.data, &id, "nonce", now).unwrap();
    create_mailbox(
        &relay.data,
        &VerifiedSignature {
            public_key: [device; 32],
            device_id: id,
            timestamp: now,
            nonce: format!("create-{device}-{provider}"),
        },
        CreateMailboxInput {
            provider: provider.into(),
            collapse_id: "9f8e7d6c5b4a39281706f5e4d3c2b1a0".into(),
            gmail_address_hmac: (provider == "gmail")
                .then(|| hmac_gmail_address(&HMAC_KEY, "someone@gmail.com")),
            client_state_hash: (provider == "outlook").then(|| sha256_bytes(b"state")),
            watcher_capability_hash: None,
            provider_subscription_id: (provider == "outlook").then(|| "current".to_string()),
            expires_at: None,
            pulse_flag: false,
        },
        now,
    )
    .unwrap()
    .mailbox_handle
}

async fn gmail(relay: &Relay, token: &str, address: &str) -> u16 {
    let data = STANDARD.encode(json!({ "emailAddress": address, "historyId": "7" }).to_string());
    reqwest::Client::new()
        .post(format!("{}/api/mail/v1/gmail/push", relay.url))
        .bearer_auth(token)
        .json(&json!({
            "message": { "data": data, "messageId": "1" },
            "subscription": "projects/test-project/subscriptions/test",
        }))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn graph(relay: &Relay, path: &str, notifications: Value) -> u16 {
    reqwest::Client::new()
        .post(format!("{}/api/mail/v1/outlook/{path}", relay.url))
        .json(&json!({ "value": notifications }))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn forged_expired_and_foreign_pubsub_tokens_send_nothing() {
    let relay = relay(pubsub()).await;
    mailbox(&relay, 1, "gmail");
    let vectors = vectors();
    for name in ["forged", "expired", "wrongAudience", "wrongAccount"] {
        let token = vectors[name].as_str().unwrap();
        assert_eq!(
            gmail(&relay, token, "someone@gmail.com").await,
            401,
            "{name}"
        );
    }
    assert_eq!(gmail(&relay, "not-a-token", "someone@gmail.com").await, 401);
    assert_eq!(relay.clock.release(), 0);
}

#[tokio::test]
async fn gmail_changes_coalesce_per_mailbox_and_reach_both_devices_once() {
    let mut relay = relay(pubsub()).await;
    let mut expected = vec![mailbox(&relay, 1, "gmail"), mailbox(&relay, 2, "gmail")];
    let token = vectors()["valid"].as_str().unwrap().to_string();
    assert_eq!(gmail(&relay, &token, "nobody@gmail.com").await, 204);
    assert_eq!(
        relay.clock.release(),
        0,
        "an unknown mailbox opens no window"
    );
    for address in ["someone@gmail.com", "Some.One@gmail.com"] {
        assert_eq!(gmail(&relay, &token, address).await, 204);
    }
    assert_eq!(relay.clock.release(), 2);
    let mut signalled = Vec::new();
    for _ in 0..2 {
        let (mailbox, signal) = relay.sent.recv().await.unwrap();
        assert_eq!(
            signal,
            MailSignal::GmailChanged {
                mailbox: mailbox.clone()
            }
        );
        signalled.push(mailbox);
    }
    expected.sort();
    signalled.sort();
    assert_eq!(signalled, expected);
    // The window is over: the next change opens a new one.
    assert_eq!(gmail(&relay, &token, "someone@gmail.com").await, 204);
    assert_eq!(relay.clock.release(), 2);
}

#[tokio::test]
async fn an_unconfigured_subscription_is_unavailable() {
    let relay = relay(None).await;
    let token = vectors()["valid"].as_str().unwrap().to_string();
    assert_eq!(gmail(&relay, &token, "someone@gmail.com").await, 503);
}

#[tokio::test]
async fn graph_validation_answers_the_token_as_plain_text() {
    let relay = relay(None).await;
    for path in ["any", "any/lifecycle"] {
        let response = reqwest::Client::new()
            .post(format!(
                "{}/api/mail/v1/outlook/{path}?validationToken=Validation%3A+abc%20d",
                relay.url
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert!(response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain"));
        assert_eq!(response.text().await.unwrap(), "Validation: abc d");
    }
}

#[tokio::test]
async fn graph_notifications_need_the_client_state_and_duplicates_signal_once() {
    let mut relay = relay(None).await;
    let handle = mailbox(&relay, 1, "outlook");
    let wrong = json!([{ "subscriptionId": "current", "clientState": "other" }]);
    assert_eq!(graph(&relay, &handle, wrong).await, 202);
    assert_eq!(
        graph(&relay, "unknown", json!([{ "clientState": "state" }])).await,
        202
    );
    assert_eq!(relay.clock.release(), 0);
    let arrived = json!({ "subscriptionId": "current", "clientState": "state" });
    assert_eq!(graph(&relay, &handle, json!([arrived, arrived])).await, 202);
    assert_eq!(graph(&relay, &handle, json!([arrived])).await, 202);
    assert_eq!(relay.clock.release(), 1);
    assert_eq!(
        relay.sent.recv().await.unwrap().1,
        MailSignal::OutlookArrived { mailbox: handle }
    );
}

#[tokio::test]
async fn changes_during_an_outage_are_one_more_signal_after_it() {
    let mut relay = relay(None).await;
    let handle = mailbox(&relay, 1, "outlook");
    let arrived = json!([{ "subscriptionId": "current", "clientState": "state" }]);
    let outage = relay.provider.clone().lock_owned().await;
    assert_eq!(graph(&relay, &handle, arrived.clone()).await, 202);
    relay.clock.opened.notified().await;
    assert_eq!(relay.clock.release(), 1);
    relay.sent.recv().await.unwrap();
    for _ in 0..3 {
        assert_eq!(graph(&relay, &handle, arrived.clone()).await, 202);
    }
    assert_eq!(relay.clock.release(), 0, "one send at a time");
    drop(outage);
    relay.clock.opened.notified().await;
    assert_eq!(relay.clock.release(), 1);
    relay.sent.recv().await.unwrap();
    // Nothing changed during that send: the next change opens a window at once.
    assert_eq!(graph(&relay, &handle, arrived).await, 202);
    assert_eq!(relay.clock.release(), 1);
}

#[tokio::test]
async fn each_lifecycle_event_asks_the_phone_for_its_action() {
    let mut relay = relay(None).await;
    let handle = mailbox(&relay, 1, "outlook");
    for (event, action) in [
        ("reauthorizationRequired", SubscriptionAction::Reauthorize),
        ("subscriptionRemoved", SubscriptionAction::Recreate),
        (
            "missed",
            SubscriptionAction::Resync {
                reason: "missed".into(),
                state: 0,
            },
        ),
    ] {
        let body = json!([
            { "subscriptionId": "current", "clientState": "state", "lifecycleEvent": event },
            { "subscriptionId": "replaced", "clientState": "state", "lifecycleEvent": event },
        ]);
        assert_eq!(
            graph(&relay, &format!("{handle}/lifecycle"), body).await,
            202
        );
        assert_eq!(relay.clock.release(), 1, "{event}");
        assert_eq!(
            relay.sent.recv().await.unwrap().1,
            MailSignal::SubscriptionAction {
                mailbox: handle.clone(),
                action
            }
        );
    }
}
