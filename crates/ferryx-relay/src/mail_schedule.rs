//! The relay's timed mail work: a jittered content-free refresh pulse every 30 minutes, one
//! attention notice for a provider subscription about to lapse, and the loss of a watching
//! computer. Every decision takes the time as an argument.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ferryx_account::mail_alerts::host_watch::expire_host_watchers;
use ferryx_account::mail_alerts::schedule::{
    expiring_subscriptions, mark_expiry_notified, pulse_devices, ExpiringSubscription,
};
use ferryx_account::service::AccountState;
use ferryx_account::store::now_secs;
use ferryx_push::signal::MailSignal;
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use tokio::task::JoinSet;

use crate::mail_hosts::announce_host;
use crate::mail_watch::{blocking, Delivery, Phones};

pub const PULSE_PERIOD_SECS: u64 = 30 * 60;
const TICK: Duration = Duration::from_secs(60);
const CONCURRENT_SENDS: usize = 64;

/// Where in each period a device is pulsed, so that devices do not wake together.
pub(crate) fn pulse_offset(device_id: &str) -> u64 {
    let digest = Sha256::digest(device_id.as_bytes());
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(first) % PULSE_PERIOD_SECS
}

/// Whether the device's slot passed in `(last, now]`.
fn pulse_due(device_id: &str, last: u64, now: u64) -> bool {
    let offset = pulse_offset(device_id);
    let slot = |at: u64| (at + PULSE_PERIOD_SECS - offset) / PULSE_PERIOD_SECS;
    slot(now) > slot(last)
}

pub struct MailSchedule {
    account: Arc<AccountState>,
    phones: Arc<dyn Phones>,
    /// The time of the previous tick; the start time until the first one, so a restart sends
    /// no burst.
    last: Mutex<u64>,
}

impl MailSchedule {
    pub fn new(account: Arc<AccountState>, phones: Arc<dyn Phones>, now: u64) -> Arc<Self> {
        Arc::new(Self {
            account,
            phones,
            last: Mutex::new(now),
        })
    }

    pub async fn tick(&self, now: u64) {
        if self.account.mail_alerts.config.lock().is_none() {
            return;
        }
        let last = std::mem::replace(&mut *self.last.lock(), now);
        self.pulse(last, now).await;
        self.expiry_notices(now).await;
        self.lost_hosts(now).await;
    }

    async fn pulse(&self, last: u64, now: u64) {
        let dir = self.account.data_dir.clone();
        let devices = match blocking(move || pulse_devices(&dir, now)).await {
            Ok(devices) => devices,
            Err(error) => {
                tracing::warn!(code = error.code, "mail pulse list failed");
                return;
            }
        };
        let mut sends = JoinSet::new();
        for device in devices.into_iter().filter(|d| pulse_due(d, last, now)) {
            if sends.len() >= CONCURRENT_SENDS {
                sends.join_next().await;
            }
            sends.spawn(self.phones.device(device, MailSignal::RefreshPulse));
        }
        while sends.join_next().await.is_some() {}
    }

    /// One notice per device however many of its subscriptions lapse; a failed one is retried
    /// at the next tick. Sends concurrently (bounded by `CONCURRENT_SENDS`) and records all
    /// delivered expiries in one SQLite transaction per tick.
    async fn expiry_notices(&self, now: u64) {
        let dir = self.account.data_dir.clone();
        let expiring = match blocking(move || expiring_subscriptions(&dir, now)).await {
            Ok(expiring) => expiring,
            Err(error) => {
                tracing::warn!(code = error.code, "mail expiry check failed");
                return;
            }
        };
        let mut by_device: BTreeMap<String, Vec<ExpiringSubscription>> = BTreeMap::new();
        for subscription in expiring {
            by_device
                .entry(subscription.device_id.clone())
                .or_default()
                .push(subscription);
        }
        let mut sends = JoinSet::new();
        let mut delivered: Vec<ExpiringSubscription> = Vec::new();
        for (device, subscriptions) in by_device {
            if sends.len() >= CONCURRENT_SENDS {
                if let Some(Ok(Some(notified))) = sends.join_next().await {
                    delivered.extend(notified);
                }
            }
            let send = self.phones.device(device, MailSignal::AttentionNotice);
            sends.spawn(async move {
                if send.await == Delivery::Delivered {
                    Some(subscriptions)
                } else {
                    None
                }
            });
        }
        while let Some(result) = sends.join_next().await {
            if let Ok(Some(notified)) = result {
                delivered.extend(notified);
            }
        }
        if !delivered.is_empty() {
            let dir = self.account.data_dir.clone();
            if let Err(error) = blocking(move || mark_expiry_notified(&dir, &delivered)).await {
                tracing::warn!(code = error.code, "mail expiry notice was not recorded");
            }
        }
    }

    async fn lost_hosts(&self, now: u64) {
        let dir = self.account.data_dir.clone();
        let lost = match blocking(move || expire_host_watchers(&dir, now)).await {
            Ok(lost) => lost,
            Err(error) => {
                tracing::warn!(code = error.code, "mail host check failed");
                return;
            }
        };
        let mut sends = JoinSet::new();
        for (handle, number) in lost {
            if sends.len() >= CONCURRENT_SENDS {
                sends.join_next().await;
            }
            let phones = Arc::clone(&self.phones);
            sends.spawn(async move {
                announce_host(&phones, handle, true, number).await;
            });
        }
        while sends.join_next().await.is_some() {}
    }

    /// Never start this on a read-only standby.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                self.tick(now_secs()).await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ferryx_account::mail_alerts::auth::VerifiedSignature;
    use ferryx_account::mail_alerts::host_watch::{register_host_watcher, HOST_LOSS_SECS};
    use ferryx_account::mail_alerts::schedule::EXPIRY_NOTICE_SECS;
    use ferryx_account::mail_alerts::storage::{
        confirm_device_challenge, create_mailbox, register_device_challenge, ApnsEnvironment,
        CreateMailboxInput, PushPlatform,
    };
    use ferryx_account::mail_alerts::MailAlertConfig;

    use crate::mail_watch::DeliveryFuture;

    const KEY: [u8; 32] = [0x33; 32];
    const T0: u64 = 1_700_000_000;

    struct LatencyPhones {
        delay: Duration,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        delivered: Arc<AtomicUsize>,
        fail_device: Option<String>,
    }

    impl LatencyPhones {
        fn new(delay: Duration, fail_device: Option<String>) -> Arc<Self> {
            Arc::new(Self {
                delay,
                in_flight: Arc::new(AtomicUsize::new(0)),
                max_in_flight: Arc::new(AtomicUsize::new(0)),
                delivered: Arc::new(AtomicUsize::new(0)),
                fail_device,
            })
        }

        fn send_fut(&self, should_fail: bool) -> DeliveryFuture {
            let delay = self.delay;
            let in_flight = Arc::clone(&self.in_flight);
            let max_in_flight = Arc::clone(&self.max_in_flight);
            let delivered = Arc::clone(&self.delivered);
            Box::pin(async move {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(delay).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                if should_fail {
                    Delivery::Failed
                } else {
                    delivered.fetch_add(1, Ordering::SeqCst);
                    Delivery::Delivered
                }
            })
        }
    }

    impl Phones for LatencyPhones {
        fn mailbox(&self, _mailbox_handle: String, _signal: MailSignal) -> DeliveryFuture {
            self.send_fut(false)
        }

        fn device_of(&self, _mailbox_handle: String, _signal: MailSignal) -> DeliveryFuture {
            self.send_fut(false)
        }

        fn device(&self, device_id: String, _signal: MailSignal) -> DeliveryFuture {
            let should_fail = self.fail_device.as_deref() == Some(device_id.as_str());
            self.send_fut(should_fail)
        }
    }

    fn seed_devices(
        dir: &std::path::Path,
        count: usize,
        expires_at: Option<u64>,
        with_host_watcher: bool,
    ) -> Arc<AccountState> {
        let mailer = Arc::new(ferryx_account::mailer::FileMailer::with_dir(
            dir.join("mail"),
        ));
        let account = Arc::new(AccountState::new(
            dir,
            "https://account.example.test",
            mailer,
        ));
        account.mail_alerts.set_config(Some(MailAlertConfig {
            token_encryption_key: KEY,
            gmail_hmac_key: [0x44; 32],
            google_allowed_audiences: Vec::new(),
        }));
        for i in 0..count {
            let dev = format!("dev-{i:04}");
            let mut pk = [0u8; 32];
            pk[..8].copy_from_slice(&(i as u64 + 1).to_be_bytes());
            let token = format!("tok-{i:04}");
            register_device_challenge(
                dir,
                &KEY,
                &dev,
                &pk,
                PushPlatform::Apns,
                &token,
                Some(ApnsEnvironment::Sandbox),
                "nonce",
                T0,
            )
            .unwrap();
            confirm_device_challenge(dir, &dev, "nonce", T0).unwrap();
            let mbx = create_mailbox(
                dir,
                &VerifiedSignature {
                    public_key: pk,
                    device_id: dev.clone(),
                    timestamp: T0,
                    nonce: format!("req-{i}"),
                },
                CreateMailboxInput {
                    provider: "imap".into(),
                    collapse_id: format!("{i:032x}"),
                    gmail_address_hmac: None,
                    client_state_hash: None,
                    watcher_capability_hash: None,
                    provider_subscription_id: None,
                    expires_at,
                    pulse_flag: false,
                },
                T0,
            )
            .unwrap();
            if with_host_watcher {
                register_host_watcher(
                    dir,
                    &VerifiedSignature {
                        public_key: pk,
                        device_id: dev,
                        timestamp: T0,
                        nonce: format!("watch-{i}"),
                    },
                    &mbx.mailbox_handle,
                    &[7u8; 32],
                    T0,
                )
                .unwrap();
            }
        }
        account
    }

    #[tokio::test]
    async fn expiry_notices_and_lost_hosts_fan_out_bounded_and_retry_failed_devices() {
        let dir = tempfile::tempdir().unwrap();
        let expires = T0 + EXPIRY_NOTICE_SECS - 60;
        let account = seed_devices(dir.path(), 80, Some(expires), true);
        let phones = LatencyPhones::new(Duration::from_millis(10), Some("dev-0005".into()));
        let schedule = MailSchedule::new(account.clone(), phones.clone(), T0);

        schedule.expiry_notices(T0).await;
        let peak = phones.max_in_flight.load(Ordering::SeqCst);
        assert!(peak > 1, "expiry_notices must fan out concurrently");
        assert!(
            peak <= CONCURRENT_SENDS,
            "concurrency must stay bounded by CONCURRENT_SENDS={CONCURRENT_SENDS}, got {peak}"
        );
        assert_eq!(phones.delivered.load(Ordering::SeqCst), 79);

        // Failed device `dev-0005` must remain un-notified and still show up in expiring_subscriptions.
        let remaining = expiring_subscriptions(dir.path(), T0).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].device_id, "dev-0005");

        // Lost hosts also fan out concurrently with bounded concurrency.
        let phones2 = LatencyPhones::new(Duration::from_millis(10), None);
        let schedule2 = MailSchedule::new(account, phones2.clone(), T0);
        schedule2.lost_hosts(T0 + HOST_LOSS_SECS).await;
        let peak_lost = phones2.max_in_flight.load(Ordering::SeqCst);
        assert!(peak_lost > 1, "lost_hosts must fan out concurrently");
        assert!(peak_lost <= CONCURRENT_SENDS);
        assert_eq!(phones2.delivered.load(Ordering::SeqCst), 80);
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_mail_schedule_fanout_10wh() {
        let dir = tempfile::tempdir().unwrap();
        let expires = T0 + EXPIRY_NOTICE_SECS - 60;
        let account = seed_devices(dir.path(), 192, Some(expires), false);
        let phones = LatencyPhones::new(Duration::from_millis(5), None);
        let schedule = MailSchedule::new(account, phones.clone(), T0);

        let started = std::time::Instant::now();
        schedule.expiry_notices(T0).await;
        let elapsed = started.elapsed();
        println!(
            "10WH_BENCH ferryx-relay::mail_schedule_expiry_fanout devices=192 rtt_ms=5 total_ms={:.2} peak_in_flight={}",
            elapsed.as_secs_f64() * 1000.0,
            phones.max_in_flight.load(Ordering::SeqCst)
        );
    }
}
