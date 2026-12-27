use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{json, Value};
use sha2::Digest as _;
use zeroize::Zeroizing;

use super::*;
use crate::mail::keystore::KeystoreError;
use crate::push::Trigger;

/// The relay's side of the contract, in memory.
#[derive(Default)]
struct Fake {
    /// `(method, path below the registry, device key, body)`.
    log: Vec<(String, String, String, Value)>,
    /// `(handle, collapse ID)`.
    mailboxes: Vec<(String, String)>,
    watch: HashMap<String, (String, i64)>,
    /// Deleted mailboxes the watcher has not acknowledged.
    watcher_pending: HashSet<String>,
    watched: HashSet<String>,
    offline: bool,
    lose_create_answer: bool,
    /// Told about every registration, so a test can push the nonce for it.
    registrations: Option<std::sync::mpsc::Sender<()>>,
    /// What the listing says about other devices on the same Gmail address.
    shared: bool,
    created: u32,
    /// The relay's time, when it refuses other timestamps.
    clock: Option<u64>,
    /// What the watcher answers an upload instead of accepting it.
    watch_refusal: Option<(u16, &'static str)>,
    alerts_off: bool,
}

impl Fake {
    /// `None` drops the connection.
    fn answer(&mut self, method: &str, path: &str, body: &Value) -> Option<(u16, Value)> {
        let handle = path.strip_prefix("/mailboxes/").unwrap_or("").to_string();
        let exists = self.mailboxes.iter().any(|(h, _)| *h == handle);
        Some(match (method, path) {
            ("POST", "/register") => {
                if let Some(sender) = &self.registrations {
                    let _ = sender.send(());
                }
                (200, json!({ "challengePending": true }))
            }
            ("POST", "/confirm") => (200, json!({ "confirmed": true })),
            ("DELETE", "/device") => (204, Value::Null),
            ("GET", "/mailboxes") => {
                let list: Vec<Value> = self
                    .mailboxes
                    .iter()
                    .map(|(h, c)| {
                        json!({
                            "mailboxHandle": h,
                            "collapseId": c,
                            "sharedWithOtherDevices": self.shared,
                        })
                    })
                    .collect();
                (200, json!({ "mailboxes": list }))
            }
            ("POST", "/mailboxes") => {
                self.created += 1;
                let handle = format!("handle{}", self.created);
                if body.get("watcherCapabilityHash").is_some() {
                    self.watched.insert(handle.clone());
                }
                let collapse = body["collapseId"].as_str().unwrap_or("").to_string();
                self.mailboxes.push((handle.clone(), collapse));
                if std::mem::take(&mut self.lose_create_answer) {
                    return None;
                }
                (201, json!({ "mailboxHandle": handle }))
            }
            ("POST", "/checkin") => {
                let list: Vec<Value> = self
                    .mailboxes
                    .iter()
                    .map(|(h, _)| {
                        let watch = self.watch.get(h);
                        json!({
                            "mailboxHandle": h,
                            "watchState": watch.map(|w| w.0.clone()),
                            "watchStateNum": watch.map_or(0, |w| w.1),
                        })
                    })
                    .collect();
                (
                    200,
                    json!({ "mailboxes": list, "alertsOff": self.alerts_off }),
                )
            }
            ("PUT", _) if handle.ends_with("/host-watcher") => {
                (200, json!({ "watchState": "active", "watchStateNum": 1 }))
            }
            ("DELETE", _) if handle.ends_with("/host-watcher") => (204, Value::Null),
            ("PUT", _) if handle.ends_with("/watch") => match self.watch_refusal {
                Some((status, code)) => (status, json!({ "code": code })),
                None => {
                    let watched = handle.trim_end_matches("/watch").to_string();
                    self.watched.insert(watched.clone());
                    self.watch.insert(watched, ("active".into(), 1));
                    (200, json!({ "watchState": "active", "watchStateNum": 1 }))
                }
            },
            ("PATCH", _) if exists => (200, json!({ "mailboxHandle": handle })),
            ("DELETE", _) if exists => {
                self.mailboxes.retain(|(h, _)| *h != handle);
                if self.watched.contains(&handle) {
                    self.watcher_pending.insert(handle);
                    (202, Value::Null)
                } else {
                    (204, Value::Null)
                }
            }
            ("DELETE", _) if self.watcher_pending.contains(&handle) => (202, Value::Null),
            _ => (404, json!({ "code": "MAILBOX_NOT_FOUND" })),
        })
    }
}

/// Reads one request, checks its signature and answers it.
fn serve(stream: TcpStream, fake: &Mutex<Fake>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace().map(str::to_string);
    let (method, path) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    );
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let Some((name, value)) = header.trim_end().split_once(": ") else {
            break;
        };
        headers.insert(name.to_ascii_lowercase(), value.to_string());
    }
    let length = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let body = String::from_utf8(body).expect("utf-8 body");

    let below = path.strip_prefix(client::BASE_PATH).expect("registry path");
    let device = headers
        .get("x-ferryx-device-key")
        .cloned()
        .unwrap_or_default();
    if below != "/register" {
        let key: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&device)
            .expect("key")
            .try_into()
            .expect("32 bytes");
        let signature = URL_SAFE_NO_PAD
            .decode(&headers["x-ferryx-signature"])
            .expect("signature");
        let timestamp = headers["x-ferryx-timestamp"].parse().expect("timestamp");
        let message =
            client::signing_string(&method, &path, &body, timestamp, &headers["x-ferryx-nonce"]);
        VerifyingKey::from_bytes(&key)
            .expect("public key")
            .verify(
                message.as_bytes(),
                &Signature::from_slice(&signature).expect("64 bytes"),
            )
            .expect("the request is signed by the device key");
    }

    let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let clock = fake.lock().unwrap().clock;
    let timestamp = headers
        .get("x-ferryx-timestamp")
        .and_then(|value| value.parse::<u64>().ok());
    if let (Some(clock), Some(timestamp)) = (clock, timestamp) {
        if timestamp.abs_diff(clock) > 300 {
            let value = json!({ "code": "TIMESTAMP_SKEW" }).to_string();
            let date = chrono::DateTime::from_timestamp(clock as i64, 0)
                .expect("time")
                .to_rfc2822();
            return write!(
                reader.get_mut(),
                "HTTP/1.1 401 X\r\nDate: {date}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{value}",
                value.len()
            );
        }
    }
    let answer = {
        let mut fake = fake.lock().unwrap();
        if fake.offline {
            None
        } else {
            let device = if below == "/register" {
                body["publicKey"].as_str().unwrap_or("").to_string()
            } else {
                device
            };
            fake.log
                .push((method.clone(), below.to_string(), device, body.clone()));
            fake.answer(&method, below, &body)
        }
    };
    if let Some((status, value)) = answer {
        let value = if value.is_null() {
            String::new()
        } else {
            value.to_string()
        };
        write!(
            reader.get_mut(),
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{value}",
            value.len()
        )?;
    }
    Ok(())
}

fn fake_relay() -> (Relay, Arc<Mutex<Fake>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let fake = Arc::new(Mutex::new(Fake::default()));
    let served = Arc::clone(&fake);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if let Err(error) = serve(stream, &served) {
                eprintln!("fake relay: {error}");
            }
        }
    });
    let relay = Relay {
        url,
        push_platform: "apns",
    };
    (relay, fake)
}

/// An installation: its data directory and a keystore that may outlive it.
#[derive(Clone)]
struct Phone {
    dir: Arc<tempfile::TempDir>,
    secrets: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl Phone {
    fn new() -> Self {
        Self {
            dir: Arc::new(tempfile::tempdir().expect("tempdir")),
            secrets: Arc::default(),
        }
    }

    fn token(&self, token: &str) {
        TokenStore::open(self)
            .expect("token store")
            .save(token, true)
            .expect("save");
    }
}

impl MailPlatform for Phone {
    fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
        Ok(self.dir.path().to_path_buf())
    }
    fn exclude_from_backup(&self, _: &Path) -> Result<(), KeystoreError> {
        Ok(())
    }
    fn load(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError> {
        Ok(self
            .secrets
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .map(Zeroizing::new))
    }
    fn store(&self, name: &str, secret: &[u8; 32]) -> Result<(), KeystoreError> {
        self.secrets
            .lock()
            .unwrap()
            .insert(name.to_string(), secret.to_vec());
        Ok(())
    }
    fn delete(&self, name: &str) -> Result<(), KeystoreError> {
        self.secrets.lock().unwrap().remove(name);
        Ok(())
    }
}

fn alerts<'a>(phone: &'a Phone, relay: &Relay, now: u64) -> Alerts<'a> {
    let mut alerts = Alerts::new(phone, relay.clone());
    alerts.now = now;
    alerts
}

fn requests(fake: &Mutex<Fake>, method: &str, path: &str) -> Vec<(String, Value)> {
    fake.lock()
        .unwrap()
        .log
        .iter()
        .filter(|(m, p, ..)| m == method && p == path)
        .map(|(_, _, device, body)| (device.clone(), body.clone()))
        .collect()
}

fn registered(phone: &Phone, relay: &Relay, now: u64) {
    phone.token("first");
    alerts(phone, relay, now).enable().expect("enable");
    alerts(phone, relay, now).confirm("nonce").expect("confirm");
}

fn imap(watched: bool) -> NewMailbox {
    NewMailbox {
        provider: "imap".into(),
        google_id_token: None,
        settings: MailboxSettings {
            watcher_capability_hash: watched.then(|| "aGFzaA==".to_string()),
            ..MailboxSettings::default()
        },
    }
}

struct Hook(Phone);

impl Syncer for Hook {
    fn sync_all(&self, _: Instant) -> HookOutcome {
        HookOutcome::Synced { inserted: 0 }
    }
    fn with_platform(&self, work: &mut dyn FnMut(&dyn MailPlatform)) {
        work(&self.0);
    }
}

#[test]
fn a_user_action_registers_and_waits_for_the_nonce_instead_of_failing() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    phone.token("first");
    let (sender, registrations) = std::sync::mpsc::channel();
    fake.lock().unwrap().registrations = Some(sender);
    std::thread::scope(|scope| {
        let (phone, relay) = (&phone, &relay);
        scope.spawn(move || {
            registrations
                .recv_timeout(Duration::from_secs(10))
                .expect("registration");
            // Takes the gate only once the pending registration is on disk.
            alerts(phone, relay, 100).confirm("nonce").expect("confirm");
        });
        alerts(phone, relay, 100)
            .waiting(Duration::from_secs(10))
            .register_first()
            .expect("registered");
    });
    alerts(&phone, &relay, 100)
        .create_mailbox("a", &imap(false))
        .expect("mailbox");
}

#[test]
fn registration_is_confirmed_by_the_pushed_nonce() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    assert_eq!(alerts(&phone, &relay, 100).status(), Ok(AlertsStatus::Off));
    phone.token("first");
    alerts(&phone, &relay, 100).enable().expect("enable");
    assert_eq!(
        alerts(&phone, &relay, 100).status(),
        Ok(AlertsStatus::Pending)
    );
    let (_, body) = requests(&fake, "POST", "/register").remove(0);
    assert_eq!(body["pushPlatform"], "apns");
    assert_eq!(body["apnsEnv"], "sandbox");
    assert_eq!(body["pushToken"], "first");

    let router = Router::new();
    register_nonce_handler(&router, relay.clone());
    let signal = json!({ "kind": "registration-nonce", "nonce": "n-1" });
    let outcome = router.dispatch(
        &Trigger::Signal(signal.as_object().unwrap().clone()),
        &Hook(phone.clone()),
        Instant::now() + Duration::from_secs(10),
    );
    assert_eq!(outcome, HookOutcome::Synced { inserted: 0 });
    assert_eq!(requests(&fake, "POST", "/confirm")[0].1["nonce"], "n-1");
    assert_eq!(
        alerts(&phone, &relay, 100).status(),
        Ok(AlertsStatus::Registered)
    );
    assert_eq!(TokenStore::open(&phone).unwrap().pending(), None);
}

#[test]
fn signatures_match_the_vectors_the_relay_verifies() {
    let file: Value = serde_json::from_str(include_str!(
        "../../../../../crates/ferryx-account/src/mail_alerts/signed_request_vectors.json"
    ))
    .expect("vectors");
    let seed_hex = file["signingKey"]["seedHex"].as_str().unwrap();
    let seed: Vec<u8> = (0..seed_hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&seed_hex[i..i + 2], 16).unwrap())
        .collect();
    let key = SigningKey::from_bytes(&seed.try_into().unwrap());
    assert_eq!(client::public_key(&key), file["signingKey"]["publicKey"]);
    for vector in file["vectors"].as_array().unwrap() {
        let text = |name: &str| vector[name].as_str().unwrap();
        let headers = client::signed_headers(
            &key,
            text("method"),
            text("path"),
            text("body"),
            vector["timestamp"].as_u64().unwrap(),
            text("nonce"),
        );
        assert_eq!(headers[3].1, text("signature"), "{}", vector["name"]);
    }
}

#[test]
fn a_rotated_token_is_registered_and_confirmed_with_the_same_identity() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    phone.token("second");
    alerts(&phone, &relay, 200)
        .run(Reason::Background)
        .expect("run");
    // The challenge is still valid: no second registration yet.
    alerts(&phone, &relay, 201)
        .run(Reason::Background)
        .expect("run");
    let registrations = requests(&fake, "POST", "/register");
    assert_eq!(registrations.len(), 2);
    assert_eq!(registrations[0].0, registrations[1].0);
    assert_eq!(registrations[1].1["pushToken"], "second");
    alerts(&phone, &relay, 202)
        .confirm("again")
        .expect("confirm");
    assert_eq!(TokenStore::open(&phone).unwrap().pending(), None);
}

#[test]
fn check_ins_keep_the_interval_unless_something_forces_them() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 1_000);
    let count = || requests(&fake, "POST", "/checkin").len();
    let run = |now: u64, reason: Reason| alerts(&phone, &relay, now).run(reason).expect("run");

    run(1_001, Reason::Foreground);
    run(1_000 + CHECKIN_INTERVAL_SECS - 1, Reason::Background);
    assert_eq!(count(), 0);
    let later = 1_000 + CHECKIN_INTERVAL_SECS;
    run(later, Reason::Background);
    assert_eq!(count(), 1);
    run(later + 1, Reason::FastAlertsSwitched);
    assert_eq!(count(), 2);
    run(later + 2, Reason::AttentionNotice);
    run(later + 3, Reason::Foreground);
    run(later + 4, Reason::Foreground);
    assert_eq!(
        count(),
        4,
        "the notice lasts until a foreground run checked in"
    );

    // A fast mailbox that is not active checks in on every run.
    let mailbox = alerts(&phone, &relay, later + 5)
        .create_mailbox("a", &imap(true))
        .expect("create");
    let handle = mailbox.handle.expect("handle");
    let before = count();
    run(later + 6, Reason::Background);
    assert_eq!(count(), before + 1);
    fake.lock()
        .unwrap()
        .watch
        .insert(handle.clone(), ("active".into(), 3));
    run(later + 7, Reason::Background);
    run(later + 8, Reason::Background);
    assert_eq!(count(), before + 2);

    // A lower number is ignored, in a signal as in an answer.
    run(
        later + 9,
        Reason::WatchSignal {
            handle,
            watch_state: "unreachable".into(),
            number: 2,
        },
    );
    let mailbox = alerts(&phone, &relay, later + 9)
        .mailbox("a")
        .expect("read")
        .expect("mailbox");
    assert_eq!(mailbox.watch_state.as_deref(), Some("active"));
    assert_eq!(mailbox.watch_state_num, 3);
    assert_eq!(count(), before + 3, "a watch signal checks in");
}

#[test]
fn a_switched_off_relay_is_learned_at_check_in_and_asked_again_every_run() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 1_000);
    let run = |now: u64| {
        alerts(&phone, &relay, now)
            .run(Reason::Background)
            .expect("run")
    };
    let off = || {
        alerts(&phone, &relay, 0)
            .load()
            .expect("read")
            .expect("state")
            .alerts_off
    };
    let later = 1_000 + CHECKIN_INTERVAL_SECS;

    fake.lock().unwrap().alerts_off = true;
    run(later);
    assert!(off());

    fake.lock().unwrap().alerts_off = false;
    run(later + 1);
    assert!(!off());
    run(later + 2);
    assert_eq!(requests(&fake, "POST", "/checkin").len(), 2);
}

#[test]
fn an_offline_removal_is_retried_and_unregisters_after_the_watcher_acknowledged() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let mailbox = alerts(&phone, &relay, 100)
        .create_mailbox("a", &imap(true))
        .expect("create");
    assert_eq!(mailbox.collapse_id.len(), 32);
    let handle = mailbox.handle.expect("handle");

    fake.lock().unwrap().offline = true;
    let failed = alerts(&phone, &relay, 101).delete_mailbox("a");
    assert!(matches!(failed, Err(AlertsError::Offline(_))), "{failed:?}");
    assert_eq!(alerts(&phone, &relay, 101).deletion_pending("a"), Ok(true));
    assert_eq!(
        alerts(&phone, &relay, 101).status(),
        Ok(AlertsStatus::Unavailable {
            reason: "RELAY_UNREACHABLE".into()
        })
    );

    fake.lock().unwrap().offline = false;
    alerts(&phone, &relay, 102)
        .run(Reason::Foreground)
        .expect("run");
    assert!(fake.lock().unwrap().mailboxes.is_empty());
    assert_eq!(alerts(&phone, &relay, 102).deletion_pending("a"), Ok(true));
    assert!(requests(&fake, "DELETE", "/device").is_empty());

    fake.lock().unwrap().watcher_pending.remove(&handle);
    alerts(&phone, &relay, 103)
        .run(Reason::Background)
        .expect("run");
    assert_eq!(alerts(&phone, &relay, 103).deletion_pending("a"), Ok(false));
    assert_eq!(requests(&fake, "DELETE", "/device").len(), 1);
    assert_eq!(alerts(&phone, &relay, 103).status(), Ok(AlertsStatus::Off));
}

#[test]
fn a_lost_create_answer_is_recovered_by_the_collapse_id() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    fake.lock().unwrap().lose_create_answer = true;
    let lost = alerts(&phone, &relay, 101).create_mailbox("a", &imap(false));
    assert!(matches!(lost, Err(AlertsError::Offline(_))), "{lost:?}");
    let mailbox = alerts(&phone, &relay, 102)
        .create_mailbox("a", &imap(false))
        .expect("create");
    assert_eq!(mailbox.handle.as_deref(), Some("handle1"));
    assert_eq!(fake.lock().unwrap().mailboxes.len(), 1);
}

#[test]
fn a_reinstall_gets_a_new_identity_although_the_keystore_kept_the_old_one() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let reinstalled = Phone {
        dir: Arc::new(tempfile::tempdir().expect("tempdir")),
        secrets: Arc::clone(&phone.secrets),
    };
    registered(&reinstalled, &relay, 200);
    let registrations = requests(&fake, "POST", "/register");
    assert_ne!(registrations[0].0, registrations[1].0);
}

#[test]
fn a_removal_that_ended_before_it_was_queued_is_found_again() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    for account in ["kept", "removed"] {
        alerts(&phone, &relay, 101)
            .create_mailbox(account, &imap(false))
            .expect("create");
    }
    // An unreadable account list removes nothing.
    let unreadable = alerts(&phone, &relay, 102)
        .reconcile_accounts(|| Err(AlertsError::Storage("locked".into())));
    assert!(unreadable.is_err());
    assert_eq!(
        alerts(&phone, &relay, 102).deletion_pending("removed"),
        Ok(false)
    );

    alerts(&phone, &relay, 103)
        .reconcile_accounts(|| Ok(vec!["kept".into()]))
        .expect("reconcile");
    assert_eq!(
        alerts(&phone, &relay, 103).deletion_pending("removed"),
        Ok(true)
    );
    alerts(&phone, &relay, 104)
        .run(Reason::Foreground)
        .expect("run");
    assert_eq!(fake.lock().unwrap().mailboxes.len(), 1);
    assert!(requests(&fake, "DELETE", "/device").is_empty());
}

#[test]
fn a_wrong_phone_clock_is_corrected_from_the_relay() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    fake.lock().unwrap().clock = Some(1_000_000);
    registered(&phone, &relay, 100);
    assert_eq!(requests(&fake, "POST", "/confirm").len(), 1);
    assert_eq!(
        alerts(&phone, &relay, 100).status(),
        Ok(AlertsStatus::Registered)
    );
}

#[test]
fn a_phone_that_never_turned_alerts_on_is_left_alone() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    phone.token("agent-alerts-only");
    alerts(&phone, &relay, 100)
        .run(Reason::Foreground)
        .expect("run");
    alerts(&phone, &relay, 100)
        .queue_mailbox_deletion("a")
        .expect("removal");
    assert!(fake.lock().unwrap().log.is_empty());
    assert!(phone.secrets.lock().unwrap().is_empty());
}

#[path = "watches_tests.rs"]
mod watches;

#[test]
fn a_computer_is_selected_without_a_server_watch_and_revoked_until_the_relay_confirms() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);

    let chosen = alerts(&phone, &relay, 100)
        .select_host("a", "me@example.com", &imap(false))
        .expect("selected");
    assert_eq!(chosen.mailbox_handle, "handle1");
    let (_, put) = requests(&fake, "PUT", "/mailboxes/handle1/host-watcher").remove(0);
    let hash = base64::engine::general_purpose::STANDARD
        .encode(sha2::Sha256::digest(chosen.capability.as_bytes()));
    assert_eq!(
        put,
        json!({ "capabilityHash": hash }),
        "the capability stays on the paired route"
    );
    let late = |now| alerts(&phone, &relay, now).hosts().unwrap()[0].late;
    assert!(!late(100));
    alerts(&phone, &relay, 200)
        .run(Reason::WatchSignal {
            handle: "handle1".into(),
            watch_state: "unreachable".into(),
            number: 2,
        })
        .ok();
    assert!(late(200));

    fake.lock().unwrap().offline = true;
    assert!(alerts(&phone, &relay, 300).remove_host("a").is_err());
    assert!(alerts(&phone, &relay, 300).hosts().unwrap().is_empty());
    fake.lock().unwrap().offline = false;
    alerts(&phone, &relay, 400)
        .run(Reason::Background)
        .expect("revoked");
    alerts(&phone, &relay, 500)
        .run(Reason::Background)
        .expect("nothing left");
    assert_eq!(
        requests(&fake, "DELETE", "/mailboxes/handle1/host-watcher").len(),
        1
    );
}

#[test]
fn a_computer_is_not_selected_while_the_server_watches_or_still_deletes() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let code = |account: &str| {
        alerts(&phone, &relay, 100)
            .select_host(account, "me@example.com", &imap(false))
            .unwrap_err()
            .code()
    };

    alerts(&phone, &relay, 100)
        .create_mailbox("a", &imap(true))
        .expect("fast");
    assert_eq!(code("a"), "SERVER_WATCH_ACTIVE");
    alerts(&phone, &relay, 100)
        .delete_mailbox("a")
        .expect("queued");
    assert_eq!(code("a"), "WATCH_DELETION_PENDING");
    assert!(fake
        .lock()
        .unwrap()
        .log
        .iter()
        .all(|(_, path, ..)| !path.ends_with("/host-watcher")));
}

struct Stored(std::sync::Mutex<String>);

impl fast::PasswordAccounts for Stored {
    fn credentials(&self, _: &str) -> Result<Option<ferryx_mail_seal::Credentials>, AlertsError> {
        Ok(Some(ferryx_mail_seal::Credentials {
            protocol: ferryx_mail_seal::Protocol::Imap,
            host: "imap.naver.com".into(),
            port: 993,
            username: "vector@naver.com".into(),
            password: self.0.lock().unwrap().clone(),
        }))
    }
}

fn stored(password: &str) -> Stored {
    Stored(std::sync::Mutex::new(password.into()))
}

/// The key pair of the vector the watcher opens.
fn watcher_keys() -> ([u8; 32], ferryx_mail_seal::PinnedKey) {
    let vector: Value = serde_json::from_str(include_str!(
        "../../../../../crates/ferryx-mail-seal/src/test_vector.json"
    ))
    .expect("vector");
    let private: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(vector["recipientPrivateKey"].as_str().expect("key"))
        .expect("base64")
        .try_into()
        .expect("32 bytes");
    let key = ferryx_mail_seal::PinnedKey {
        key_id: "k1".into(),
        public_key: ferryx_mail_seal::public_key(&private),
    };
    (private, key)
}

fn sources(accounts: &Stored) -> fast::FastSources<'_> {
    fast::FastSources {
        accounts,
        key: Ok(watcher_keys().1),
    }
}

/// The device ID, envelope and opened password of each upload to `handle`.
fn uploads(fake: &Mutex<Fake>, handle: &str) -> Vec<(u64, String)> {
    requests(fake, "PUT", &format!("/mailboxes/{handle}/watch"))
        .into_iter()
        .map(|(device, body)| {
            assert!(!body.to_string().contains("secret"), "sealed: {body}");
            let key: Vec<u8> = URL_SAFE_NO_PAD.decode(device).expect("device key");
            let device_id: String = sha2::Sha256::digest(&key)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let envelope: ferryx_mail_seal::Envelope =
                serde_json::from_value(body).expect("envelope");
            let opened = ferryx_mail_seal::open(&watcher_keys().0, &device_id, handle, &envelope)
                .expect("the watcher opens it");
            (envelope.version, opened.password.clone())
        })
        .collect()
}

#[test]
fn turning_fast_alerts_on_needs_consent_and_a_key_and_uploads_sealed() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = stored("secret-1");
    let at = |now| alerts(&phone, &relay, now);

    let refused = at(100)
        .turn_fast_on("a", 0, &sources(&accounts))
        .expect("answered");
    assert_eq!(refused.problem.as_deref(), Some("MAIL_WATCH_CONSENT"));
    let unkeyed = fast::FastSources {
        accounts: &accounts,
        key: Err(ferryx_mail_seal::PinnedKeyError::Unconfigured),
    };
    let unavailable = at(100)
        .turn_fast_on("a", fast::CONSENT_VERSION, &unkeyed)
        .expect("answered");
    assert_eq!(
        unavailable.problem.as_deref(),
        Some("MAIL_WATCH_KEY_MISSING")
    );
    at(100).maintain_fast(&sources(&accounts));
    assert!(
        requests(&fake, "POST", "/mailboxes").is_empty(),
        "nothing leaves before consent"
    );

    let on = at(100)
        .turn_fast_on("a", fast::CONSENT_VERSION, &sources(&accounts))
        .expect("on");
    assert_eq!(on.problem, None);
    let record = at(100).load().unwrap().unwrap().fast["a"].clone();
    assert_eq!(
        (record.consent_version, record.consented_at),
        (fast::CONSENT_VERSION, 100)
    );
    assert_eq!(uploads(&fake, "handle1")[0].1, "secret-1");
    let slot = at(100).slots().unwrap()["a"].id.clone();
    assert_eq!(
        requests(&fake, "POST", "/mailboxes")[0].1["collapseId"],
        json!(slot)
    );

    // Unchanged credentials are not sent again; a changed password is.
    at(101).maintain_fast(&sources(&accounts));
    assert_eq!(uploads(&fake, "handle1").len(), 1);
    *accounts.0.lock().unwrap() = "secret-2".into();
    at(102).maintain_fast(&sources(&accounts));
    let sent = uploads(&fake, "handle1");
    assert_eq!(sent[1].1, "secret-2");
    assert!(sent[1].0 > sent[0].0);
}

#[test]
fn a_lost_record_is_uploaded_again_and_a_rejected_password_is_not() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = stored("secret-1");
    let at = |now| alerts(&phone, &relay, now);
    at(100)
        .turn_fast_on("a", fast::CONSENT_VERSION, &sources(&accounts))
        .expect("on");
    let report = |state: &str, number| Reason::WatchSignal {
        handle: "handle1".into(),
        watch_state: state.into(),
        number,
    };

    fake.lock()
        .unwrap()
        .watch
        .insert("handle1".into(), ("missing".into(), 2));
    at(200).run(report("missing", 2)).ok();
    at(200).maintain_fast(&sources(&accounts));
    assert_eq!(uploads(&fake, "handle1").len(), 2);

    fake.lock()
        .unwrap()
        .watch
        .insert("handle1".into(), ("login-rejected".into(), 3));
    at(300).run(report("login-rejected", 3)).ok();
    at(300).maintain_fast(&sources(&accounts));
    at(301).maintain_fast(&sources(&accounts));
    assert_eq!(uploads(&fake, "handle1").len(), 2);
    *accounts.0.lock().unwrap() = "secret-2".into();
    at(302).maintain_fast(&sources(&accounts));
    assert_eq!(uploads(&fake, "handle1").len(), 3);
    // A stale action changes nothing.
    at(303).run(report("missing", 0)).ok();
    at(303).maintain_fast(&sources(&accounts));
    assert_eq!(uploads(&fake, "handle1").len(), 3);
}

#[test]
fn turning_fast_alerts_off_offline_stays_pending_until_the_watcher_acknowledges() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = stored("secret-1");
    let at = |now| alerts(&phone, &relay, now);
    at(100)
        .turn_fast_on("a", fast::CONSENT_VERSION, &sources(&accounts))
        .expect("on");
    let slot = at(100).slots().unwrap()["a"].id.clone();

    fake.lock().unwrap().offline = true;
    at(101).turn_fast_off("a").expect("off");
    assert_eq!(at(101).deletion_pending("a"), Ok(true));
    fake.lock().unwrap().offline = false;
    at(102).run(Reason::Background).expect("sent");
    assert_eq!(at(102).deletion_pending("a"), Ok(true));
    // Nothing is uploaded again without the switch.
    at(102).maintain_fast(&sources(&accounts));
    assert_eq!(uploads(&fake, "handle1").len(), 1);
    fake.lock().unwrap().watcher_pending.remove("handle1");
    at(103).run(Reason::Background).expect("acknowledged");
    assert_eq!(at(103).deletion_pending("a"), Ok(false));
    // Local alerts keep the account's slot.
    assert_eq!(at(103).slots().unwrap()["a"].id, slot);
}

#[test]
fn a_refused_provider_switches_off_and_removes_the_record() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    fake.lock().unwrap().watch_refusal = Some((422, "PROVIDER_UNCONFIRMED"));
    let change = alerts(&phone, &relay, 100)
        .turn_fast_on("a", fast::CONSENT_VERSION, &sources(&stored("secret-1")))
        .expect("answered");
    assert_eq!(change.problem.as_deref(), Some("PROVIDER_UNCONFIRMED"));
    assert_eq!(alerts(&phone, &relay, 100).fast_on("a"), Ok(false));
    assert!(fake.lock().unwrap().mailboxes.is_empty());
}

#[test]
fn switching_from_a_computer_uploads_only_after_the_relay_confirms_the_revocation() {
    let (relay, fake) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = stored("secret-1");
    alerts(&phone, &relay, 100)
        .select_host("a", "me@example.com", &imap(false))
        .expect("selected");

    fake.lock().unwrap().offline = true;
    let failed = alerts(&phone, &relay, 101)
        .turn_fast_on("a", fast::CONSENT_VERSION, &sources(&accounts))
        .expect("answered");
    assert_eq!(failed.problem.as_deref(), Some("RELAY_UNREACHABLE"));
    assert_eq!(alerts(&phone, &relay, 101).fast_on("a"), Ok(false));
    assert!(uploads(&fake, "handle1").is_empty());

    fake.lock().unwrap().offline = false;
    let on = alerts(&phone, &relay, 102)
        .turn_fast_on("a", fast::CONSENT_VERSION, &sources(&accounts))
        .expect("on");
    assert_eq!(on.problem, None);
    let order: Vec<String> = fake
        .lock()
        .unwrap()
        .log
        .iter()
        .map(|(method, path, ..)| format!("{method} {path}"))
        .filter(|line| line.ends_with("watch") || line.ends_with("watcher"))
        .collect();
    assert_eq!(
        order,
        [
            "PUT /mailboxes/handle1/host-watcher",
            "DELETE /mailboxes/handle1/host-watcher",
            "PUT /mailboxes/handle1/watch",
        ]
    );
}

/// A sync that failed for every account.
struct Unreachable(Phone, std::sync::Mutex<Vec<String>>);

impl Syncer for Unreachable {
    fn sync_all(&self, _: Instant) -> HookOutcome {
        HookOutcome::Failed
    }
    fn with_platform(&self, work: &mut dyn FnMut(&dyn MailPlatform)) {
        work(&self.0);
    }
    fn post_fallback(&self, account_id: &str) {
        self.1.lock().unwrap().push(account_id.to_string());
    }
}

#[test]
fn a_watched_signal_whose_sync_fails_posts_the_accounts_fallback() {
    let (relay, _) = fake_relay();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    alerts(&phone, &relay, 100)
        .create_mailbox("a", &imap(false))
        .expect("create");
    let router = crate::push::Router::new();
    fast::register_handler(&router, relay.clone());
    let syncer = Unreachable(phone.clone(), Default::default());
    let fields = json!({ "kind": "watched-arrived", "mailbox": "handle1" });
    let trigger = Trigger::Signal(fields.as_object().expect("object").clone());

    for _ in 0..2 {
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            router.dispatch(&trigger, &syncer, deadline),
            HookOutcome::Failed
        );
    }
    // The same identifier both times, so the second replaces the first.
    assert_eq!(*syncer.1.lock().unwrap(), ["a", "a"]);
}
