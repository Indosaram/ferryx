use super::*;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

const CAPABILITY: &str = "capability-0123456789-0123456789-abc";
const KEY: [u8; 32] = [7; 32];

#[derive(Default)]
struct Phones {
    unpaired: AtomicBool,
    seq: AtomicU64,
}

impl PairedPhones for Phones {
    fn paired(&self, _: &str) -> bool {
        !self.unpaired.load(Ordering::SeqCst)
    }

    fn seal_key(&self, _: &str) -> Option<(String, u64)> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        Some((URL_SAFE_NO_PAD.encode(KEY), seq))
    }
}

#[derive(Default)]
struct Relay {
    requests: Mutex<Vec<(String, HeaderMap, Bytes)>>,
    answer: Mutex<StatusCode>,
    asked: Notify,
}

impl Relay {
    fn answer(&self, status: StatusCode) {
        *self.answer.lock().unwrap() = status;
    }

    fn envelopes(&self) -> Vec<crate::remote::push_seal::SealedEnvelope> {
        let mut envelopes = Vec::new();
        for (_, _, body) in self.requests.lock().unwrap().iter() {
            envelopes.push(serde_json::from_slice(body).unwrap());
        }
        envelopes
    }
}

fn unsealed(envelope: &crate::remote::push_seal::SealedEnvelope) -> serde_json::Value {
    let plain = crate::remote::push_seal::unseal_push_envelope(&KEY, envelope).unwrap();
    serde_json::from_slice(&plain).unwrap()
}

async fn relay() -> (String, Arc<Relay>) {
    let fake = Arc::new(Relay::default());
    let seen = Arc::clone(&fake);
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let seen = Arc::clone(&seen);
        async move {
            let answer = *seen.answer.lock().unwrap();
            seen.requests
                .lock()
                .unwrap()
                .push((uri.path().to_string(), headers, body));
            seen.asked.notify_one();
            answer
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, fake)
}

fn request(relay_url: &str) -> HostWatchRequest {
    HostWatchRequest {
        account_email: "me@example.com".into(),
        phone_account_id: "a".into(),
        mailbox_handle: "handle1".into(),
        relay_url: relay_url.into(),
        capability: CAPABILITY.into(),
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    relay: Arc<Relay>,
    phones: Arc<Phones>,
    watcher: Watcher,
    accounts: HashSet<String>,
}

async fn fixture() -> Fixture {
    let (url, relay) = relay().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE);
    select(
        &path,
        HostWatch::new("device-1", "host-account", request(&url)).unwrap(),
    )
    .unwrap();
    let phones = Arc::new(Phones::default());
    let watcher = Watcher::new(path.clone(), phones.clone()).unwrap();
    Fixture {
        _dir: dir,
        path,
        relay,
        phones,
        watcher,
        accounts: HashSet::from(["host-account".to_string()]),
    }
}

fn paths(relay: &Relay) -> Vec<String> {
    relay
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|(path, ..)| path.clone())
        .collect()
}

fn new_mail(account_id: &str) -> MailEvent {
    MailEvent::NewMail {
        account_id: account_id.into(),
        email_id: "e1".into(),
        message_id: "<1@x>".into(),
        sender: "Kim".into(),
        subject: "Quarterly numbers".into(),
        category: "newsletter".into(),
        cursor: 1,
        epoch: 1,
    }
}

#[test]
fn only_an_encrypted_relay_and_a_known_account_are_accepted() {
    for url in [
        "http://relay.example.com",
        "ftp://relay.example.com",
        "not a url",
    ] {
        assert!(HostWatch::new("d", "a", request(url)).is_none(), "{url}");
    }
    assert!(HostWatch::new("d", "a", request("https://relay.example.com/")).is_some());
    let accounts = [("1", "Me@Example.com")];
    assert_eq!(
        account_for_email(accounts, " me@example.com"),
        Some("1".into())
    );
    assert_eq!(account_for_email(accounts, "other@example.com"), None);
}

fn synced(connected: bool) -> MailEvent {
    MailEvent::Connection {
        account_id: "host-account".into(),
        connected,
    }
}

#[tokio::test]
async fn check_ins_keep_their_interval_and_stop_without_the_account() {
    let f = fixture().await;
    f.watcher.tick(1_000, &f.accounts).await;
    assert!(paths(&f.relay).is_empty(), "no sync has succeeded yet");
    f.watcher.on_event(synced(true), 1_000).await;
    f.watcher.tick(1_000, &f.accounts).await;
    f.watcher
        .tick(1_000 + CHECKIN_INTERVAL_SECS - 1, &f.accounts)
        .await;
    assert_eq!(paths(&f.relay), ["/api/mail/v1/host-watch/handle1/checkin"]);
    f.watcher
        .tick(1_000 + CHECKIN_INTERVAL_SECS, &f.accounts)
        .await;
    assert_eq!(paths(&f.relay).len(), 2);
    f.watcher
        .tick(1_000 + 3 * CHECKIN_INTERVAL_SECS, &HashSet::new())
        .await;
    f.watcher
        .on_event(
            MailEvent::AuthRequired {
                account_id: "host-account".into(),
                provider: "gmail".into(),
                reason: "revoked".into(),
            },
            1_000,
        )
        .await;
    f.watcher
        .tick(1_000 + 4 * CHECKIN_INTERVAL_SECS, &f.accounts)
        .await;
    assert_eq!(
        paths(&f.relay).len(),
        2,
        "a computer that cannot watch is silent"
    );
}

#[tokio::test]
async fn a_computer_whose_sync_failed_or_stopped_does_not_check_in() {
    let failures = [
        synced(false),
        MailEvent::Sync {
            account_id: "host-account".into(),
            state: "error".into(),
            error: Some("parse".into()),
        },
    ];
    for failure in failures {
        let f = fixture().await;
        f.watcher.on_event(synced(true), 1_000).await;
        f.watcher.on_event(failure, 1_001).await;
        f.watcher.tick(1_002, &f.accounts).await;
        assert!(paths(&f.relay).is_empty());
    }

    let f = fixture().await;
    f.watcher.on_event(synced(true), 1_000).await;
    f.watcher
        .tick(1_000 + MAX_SYNC_SILENCE_SECS + 1, &f.accounts)
        .await;
    assert!(
        paths(&f.relay).is_empty(),
        "a silent sync worker is not healthy"
    );
    f.watcher.on_event(synced(true), 10_000).await;
    f.watcher.tick(10_000, &f.accounts).await;
    assert_eq!(paths(&f.relay).len(), 1);
}

#[tokio::test]
async fn new_mail_leaves_only_sealed_and_without_a_push_credential() {
    let f = fixture().await;
    f.watcher.on_event(new_mail("another-account"), 1_000).await;
    f.watcher.send_due(1_000).await;
    assert!(paths(&f.relay).is_empty());
    f.watcher.on_event(new_mail("host-account"), 1_000).await;
    f.watcher.send_due(1_000).await;

    let requests = f.relay.requests.lock().unwrap();
    let (path, headers, body) = &requests[0];
    assert_eq!(path, "/api/mail/v1/host-watch/handle1/signal");
    assert_eq!(
        headers[header::AUTHORIZATION],
        format!("Bearer {CAPABILITY}")
    );
    let text = String::from_utf8(body.to_vec()).unwrap();
    for secret in ["Kim", "Quarterly", "me@example.com", "1@x"] {
        assert!(!text.contains(secret), "{secret}");
    }
    let envelope: crate::remote::push_seal::SealedEnvelope = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (envelope.grant.as_str(), envelope.kind.as_str()),
        ("device-1", "new-mail")
    );
    let plain = unsealed(&envelope);
    assert_eq!(plain["title"], "Kim");
    assert_eq!(plain["category"], "newsletter");
    assert_eq!(plain["account"], "a");
    assert_eq!(plain["body"], "Quarterly numbers");
    // Pinned by the phone's `the_key_matches_the_extension`.
    assert_eq!(
        plain["mail_key"],
        "mail-new:0b5af033c02a935cc0f5e6904245d1cc78657039374e69430bd4fff220a99770"
    );
}

#[tokio::test]
async fn an_alert_the_relay_did_not_take_is_sealed_again_after_its_backoff() {
    let f = fixture().await;
    f.relay.answer(StatusCode::BAD_GATEWAY);
    f.watcher.on_event(new_mail("host-account"), 1_000).await;
    assert!(
        paths(&f.relay).is_empty(),
        "receiving events never waits for the relay"
    );
    f.watcher.send_due(1_000).await;
    f.watcher.send_due(1_000 + RETRY_SECS - 1).await;
    assert_eq!(paths(&f.relay).len(), 1);
    f.relay.answer(StatusCode::OK);
    f.watcher.send_due(1_000 + RETRY_SECS).await;
    f.watcher.send_due(2_000).await;

    let sent = f.relay.envelopes();
    assert_eq!(sent.len(), 2);
    // The phone's replay check accepts both, and their `mail_key` announces the message once.
    assert!(sent[1].seq > sent[0].seq);
    assert_ne!(sent[1].id, sent[0].id);
    assert_eq!(
        unsealed(&sent[1])["mail_key"],
        unsealed(&sent[0])["mail_key"]
    );
}

#[tokio::test]
async fn the_newest_alerts_wait_and_for_an_hour_at_most() {
    let f = fixture().await;
    for n in 0..=MAX_WAITING_ALERTS {
        let mut mail = new_mail("host-account");
        if let MailEvent::NewMail { subject, .. } = &mut mail {
            *subject = n.to_string();
        }
        f.watcher.on_event(mail, 1_000).await;
    }
    f.watcher.send_due(1_000).await;
    let sent = f.relay.envelopes();
    assert_eq!(sent.len(), MAX_WAITING_ALERTS);
    assert_eq!(unsealed(&sent[0])["body"], "1");

    f.watcher.on_event(new_mail("host-account"), 1_000).await;
    f.watcher.send_due(1_000 + MAX_ALERT_AGE_SECS).await;
    assert_eq!(paths(&f.relay).len(), MAX_WAITING_ALERTS);
}

#[tokio::test]
async fn a_queued_alert_wakes_the_sender() {
    let f = fixture().await;
    let arrival = async {
        let mail = new_mail("host-account");
        f.watcher.on_event(mail, unix_now()).await;
        f.relay.asked.notified().await;
    };
    let sent = async {
        tokio::select! {
            () = f.watcher.deliver() => {}
            () = arrival => {}
        }
    };
    tokio::time::timeout(Duration::from_secs(30), sent)
        .await
        .expect("the relay was asked");
}

#[tokio::test]
async fn missed_events_stop_the_check_ins_until_the_next_successful_sync() {
    let f = fixture().await;
    f.watcher.on_event(synced(true), 1_000).await;
    let (sender, receiver) = broadcast::channel(1);
    for connected in [false, true] {
        assert!(sender.send(synced(connected)).is_ok());
    }
    let Err(RecvError::Lagged(missed)) = next_event(&mut Some(receiver)).await else {
        panic!("an overwritten event is reported");
    };
    f.watcher.on_missed_events(missed);
    f.watcher.tick(1_000, &f.accounts).await;
    assert!(paths(&f.relay).is_empty(), "it may have failed");
    f.watcher.on_event(synced(true), 1_001).await;
    f.watcher.tick(1_001, &f.accounts).await;
    assert_eq!(paths(&f.relay).len(), 1);
}

#[tokio::test]
async fn revocation_and_unpairing_forget_the_selection() {
    let f = fixture().await;
    f.relay.answer(StatusCode::UNAUTHORIZED);
    f.watcher.on_event(synced(true), 1_000).await;
    f.watcher.tick(1_000, &f.accounts).await;
    assert!(load(&f.path).unwrap().is_empty());
    f.watcher.on_event(new_mail("host-account"), 1_000).await;
    f.watcher.send_due(1_000).await;
    assert_eq!(paths(&f.relay).len(), 1);

    let f = fixture().await;
    f.watcher.on_event(new_mail("host-account"), 1_000).await;
    f.phones.unpaired.store(true, Ordering::SeqCst);
    f.watcher.on_event(new_mail("host-account"), 1_000).await;
    f.watcher.send_due(1_000).await;
    f.watcher.tick(1_000, &f.accounts).await;
    assert!(paths(&f.relay).is_empty());
    assert!(load(&f.path).unwrap().is_empty());

    let f = fixture().await;
    revoke(&f.path, "another-device", "handle1").unwrap();
    assert_eq!(load(&f.path).unwrap().len(), 1);
    revoke(&f.path, "device-1", "handle1").unwrap();
    assert!(load(&f.path).unwrap().is_empty());
}
