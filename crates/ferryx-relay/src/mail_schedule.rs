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
    /// at the next tick.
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
        for (device, subscriptions) in by_device {
            if self
                .phones
                .device(device, MailSignal::AttentionNotice)
                .await
                != Delivery::Delivered
            {
                continue;
            }
            let dir = self.account.data_dir.clone();
            if let Err(error) = blocking(move || mark_expiry_notified(&dir, &subscriptions)).await {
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
        for (handle, number) in lost {
            announce_host(&self.phones, handle, true, number).await;
        }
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
