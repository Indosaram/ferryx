//! Relay load: 10,000 registered phones, one full refresh pulse cycle and a 100 signals per
//! second burst through the watcher's signal route, against a loopback stand-in for APNs.
//!
//! Ignored by default. Run it on a build host:
//! `cargo test --release --manifest-path crates/ferryx-relay/Cargo.toml --test mail_load -- --ignored --nocapture`
//!
//! The pulse cycle is driven with explicit times, so its thirty minutes run back to back.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path as AxumPath, State};
use axum::routing::post;
use axum::Router;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ferryx_account::mail_alerts::auth::VerifiedSignature;
use ferryx_account::mail_alerts::storage::{
    confirm_device_challenge, create_mailbox, register_device_challenge, ApnsEnvironment,
    CreateMailboxInput, PushPlatform,
};
use ferryx_account::mail_alerts::MailAlertConfig;
use ferryx_account::service::AccountState;
use ferryx_account::store::now_secs;
use ferryx_push::apns::{ApnsCredentials, ApnsSender};
use ferryx_push::service::MailPushService;
use ferryx_relay::mail_push::install;
use ferryx_relay::mail_schedule::{MailSchedule, PULSE_PERIOD_SECS};
use ferryx_relay::mail_watch::{router, MailWatch, Phones, Watcher};

const DEVICES: usize = 10_000;
const SIGNALS_PER_SECOND: usize = 100;
const BURST_SECS: usize = 60;
const P95_LIMIT: Duration = Duration::from_secs(2);
/// Ceiling for this whole process, which also holds the fake provider and the client.
const PEAK_MEMORY_LIMIT_KIB: u64 = 1024 * 1024;
const KEY: [u8; 32] = [0x11; 32];
const TOKEN: &str = "internal-token-of-at-least-32-characters";

/// Accepted pushes by device token: (pulses, mailbox signals).
type Receipts = Arc<Mutex<HashMap<String, (u32, u32)>>>;

async fn accept(State(receipts): State<Receipts>, AxumPath(token): AxumPath<String>, body: String) {
    let mut receipts = receipts.lock().unwrap();
    let entry = receipts.entry(token).or_default();
    if body.contains("refresh-pulse") {
        entry.0 += 1;
    } else if body.contains("watched-arrived") {
        entry.1 += 1;
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    origin
}

fn token(device: usize) -> String {
    format!("{device:064x}")
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

/// Registers every device with one mailbox and returns the mailbox handles.
fn register(dir: &std::path::Path) -> Vec<String> {
    let now = now_secs();
    (0..DEVICES)
        .map(|i| {
            let device_id = format!("load-device-{i}");
            let mut public_key = [0u8; 32];
            public_key[..8].copy_from_slice(&(i as u64).to_le_bytes());
            register_device_challenge(
                dir,
                &KEY,
                &device_id,
                &public_key,
                PushPlatform::Apns,
                &token(i),
                Some(ApnsEnvironment::Production),
                "nonce",
                now,
            )
            .unwrap();
            confirm_device_challenge(dir, &device_id, "nonce", now).unwrap();
            create_mailbox(
                dir,
                &VerifiedSignature {
                    public_key,
                    device_id,
                    timestamp: now,
                    nonce: "create".into(),
                },
                CreateMailboxInput {
                    provider: "imap".into(),
                    collapse_id: format!("{i:032x}"),
                    gmail_address_hmac: None,
                    client_state_hash: None,
                    watcher_capability_hash: Some([3; 32]),
                    provider_subscription_id: None,
                    expires_at: None,
                    pulse_flag: false,
                },
                now,
            )
            .unwrap()
            .mailbox_handle
        })
        .collect()
}

/// A Linux `/proc/self/status` value in KiB. `None` elsewhere.
fn memory_kib(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with(field))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn p95(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[(samples.len() * 95).div_ceil(100) - 1]
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "load test: run explicitly on a build host"]
async fn ten_thousand_devices_take_a_pulse_cycle_and_a_signal_burst() {
    ferryx_remote_core::install_crypto_provider();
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
    let data = dir.path().to_path_buf();
    let handles = tokio::task::spawn_blocking(move || register(&data))
        .await
        .unwrap();

    let receipts = Receipts::default();
    let apns = serve(
        Router::new()
            .route("/3/device/{token}", post(accept))
            .with_state(receipts.clone()),
    )
    .await;
    // A throwaway P-256 key, so provider tokens are really signed.
    let key = rcgen::KeyPair::generate().unwrap();
    // PEM bodies wrap at 64 columns; the key parser refuses one long line.
    let der = BASE64.encode(key.serialized_der());
    let body: Vec<&str> = der
        .as_bytes()
        .chunks(64)
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect();
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        body.join("\n")
    );
    let sender = ApnsSender::for_test(
        ApnsCredentials::for_test(pem, "HLC2K69Y8G", "5DUM8WPB4C"),
        "com.ferryx.mobile".into(),
        client(),
        apns,
    );
    let push = Arc::new(MailPushService::new(Some(Arc::new(sender)), None));
    let signals = install(&account, push, None).unwrap();
    let phones: Arc<dyn Phones> = Arc::new(signals.clone());

    let start = now_secs();
    let schedule = MailSchedule::new(account.clone(), phones.clone(), start);
    let watch = MailWatch::new(
        account.clone(),
        Some(phones),
        Some(Watcher::new("http://127.0.0.1:1", TOKEN.into()).unwrap()),
        start,
    );
    let relay = serve(router(watch)).await;
    let memory_before = memory_kib("VmRSS:");

    let pulse_cycle = async {
        let mut ticks = Vec::new();
        for minute in 1..=PULSE_PERIOD_SECS / 60 {
            let began = Instant::now();
            schedule.tick(start + minute * 60).await;
            ticks.push(began.elapsed());
        }
        ticks
    };
    let burst = async {
        let client = client();
        let url = format!("{relay}/api/account/v1/mail-alerts/watcher/signal");
        // The pacing is the load under test.
        let mut pace = tokio::time::interval(Duration::from_secs(1) / SIGNALS_PER_SECOND as u32);
        let mut calls = tokio::task::JoinSet::new();
        for n in 0..SIGNALS_PER_SECOND * BURST_SECS {
            pace.tick().await;
            let request = client
                .post(&url)
                .bearer_auth(TOKEN)
                .json(&serde_json::json!({ "mailboxHandle": handles[n % DEVICES] }));
            calls.spawn(async move {
                let began = Instant::now();
                let status = request.send().await.map(|answer| answer.status().as_u16());
                (status.ok(), began.elapsed())
            });
        }
        calls.join_all().await
    };
    let (ticks, calls) = tokio::join!(pulse_cycle, burst);

    let accepted = calls
        .iter()
        .filter(|(status, _)| *status == Some(200))
        .count();
    let latency = p95(calls.iter().map(|(_, took)| *took).collect());
    let receipts = receipts.lock().unwrap();
    let pulsed_once = (0..DEVICES)
        .filter(|i| receipts.get(&token(*i)).is_some_and(|r| r.0 == 1))
        .count();
    let received: u32 = receipts.values().map(|r| r.1).sum();
    let peak = memory_kib("VmHWM:");
    println!(
        "devices={DEVICES} signals_sent={} accepted={accepted} received={received} \
         pulsed_once={pulsed_once} signal_p95={latency:?} slowest_pulse_tick={:?} \
         rss_before_kib={memory_before:?} peak_rss_kib={peak:?}",
        calls.len(),
        ticks.iter().max().unwrap(),
    );
    println!("{}", signals.metrics_text());

    assert_eq!(accepted, calls.len(), "a signal was not accepted");
    assert_eq!(received as usize, accepted, "an accepted signal was lost");
    assert_eq!(pulsed_once, DEVICES, "a device missed its pulse or got two");
    assert!(latency < P95_LIMIT, "{latency:?}");
    if let Some(peak) = peak {
        assert!(peak < PEAK_MEMORY_LIMIT_KIB, "{peak} KiB");
    }
}
