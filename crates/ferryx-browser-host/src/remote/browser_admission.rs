//! Remote Browser Screencast Admission & Concurrency Controller
//! Authoritative Spec: docs/plans/REMOTE_BROWSER_SCREENCAST_PLAN_2026-09-17.md (§4.3, §4.4, §5, §6.2, §8.1)

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// Canonical concurrency budgets re-exported from `remote_driver`.
pub use crate::browser::remote_driver::{
    MAX_CAPTURED_BROWSERS, MAX_CONCURRENT_CAPTURED_BROWSERS, MAX_GLOBAL_DRIVERS,
    MAX_VIEWERS_PER_BROWSER,
};
/// Capture transitions a subscriber may fall behind before lagging. Up to `MAX_CAPTURED_BROWSERS`
/// tabs share this broadcast channel, so every event carries `(browser_id, capturing)` and a
/// lagged subscriber reconciles its tab directly through `AdmissionController::should_capture`.
const CAPTURE_CHANNEL_CAPACITY: usize = 64 * MAX_CAPTURED_BROWSERS;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
pub const SUBSCRIPTION_TTL: Duration = Duration::from_secs(15);
pub const SWEEPER_INTERVAL: Duration = Duration::from_secs(2);
pub const READY_TIMEOUT: Duration = Duration::from_secs(10);
pub const ACK_PROGRESS_DEADLINE: Duration = Duration::from_secs(10);

pub const COMMAND_RATE_LIMIT_PER_SEC: f64 = 20.0;
pub const COMMAND_BURST_MAX: f64 = 40.0;
pub const CLAIM_RATE_LIMIT_PER_SEC: f64 = 2.0;
pub const CLAIM_BURST_MAX: f64 = 2.0;
pub const EVAL_RATE_LIMIT_PER_SEC: f64 = 1.0;
pub const EVAL_BURST_MAX: f64 = 1.0;

pub const CONTROL_QUEUE_MAX_COUNT: usize = 16;
pub const CONTROL_QUEUE_MAX_BYTES: usize = 1024 * 1024; // 1 MiB

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionOutcome {
    /// Carries the admitted frame back so the caller sends it without cloning.
    Admit(Vec<u8>),
    PermanentDrop(String),
    Backpressured(String),
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverLease {
    pub device_id: String,
    pub connection_id: String,
    pub subscription_id: String,
    pub browser_id: String,
    pub lease_epoch: u64,
    pub expires_at: Instant,
}

pub struct DriverBroker {
    current_lease: Mutex<HashMap<String, DriverLease>>,
    epoch_counter: AtomicU64,
    reclaim_tx: tokio::sync::broadcast::Sender<String>,
    /// The service-side broker whose epoch floor every admission epoch must clear, because the
    /// gateway forces the admission epoch onto that broker (A9).
    service_broker: Mutex<Option<Arc<crate::browser::remote_driver::RemoteDriverBroker>>>,
}

/// Why a driver claim was refused. Converts to the wire code string the WS layer sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverClaimError {
    /// Another device and subscription holds an unexpired lease.
    DriverBusy,
}

impl DriverClaimError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::DriverBusy => "BROWSER_DRIVER_BUSY",
        }
    }
}

impl std::fmt::Display for DriverClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl From<DriverClaimError> for String {
    fn from(err: DriverClaimError) -> Self {
        err.code().to_string()
    }
}

impl Default for DriverBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl DriverBroker {
    pub fn new() -> Self {
        let (reclaim_tx, _) = tokio::sync::broadcast::channel(64);
        Self {
            current_lease: Mutex::new(HashMap::new()),
            epoch_counter: AtomicU64::new(1),
            reclaim_tx,
            service_broker: Mutex::new(None),
        }
    }

    /// Makes new admission epochs adopt the service broker's epoch floor.
    pub fn attach_service_broker(
        &self,
        broker: Arc<crate::browser::remote_driver::RemoteDriverBroker>,
    ) {
        *self.service_broker.lock() = Some(broker);
    }

    pub fn subscribe_reclaim(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.reclaim_tx.subscribe()
    }

    pub fn claim_driver(
        &self,
        device_id: &str,
        connection_id: &str,
        subscription_id: &str,
        browser_id: &str,
        now: Instant,
    ) -> Result<DriverLease, DriverClaimError> {
        let mut guard = self.current_lease.lock();
        guard.retain(|_, lease| now < lease.expires_at);

        if let Some(existing) = guard.get(browser_id) {
            if existing.device_id == device_id
                && existing.connection_id == connection_id
                && existing.subscription_id == subscription_id
                && existing.browser_id == browser_id
            {
                let renewed = DriverLease {
                    device_id: device_id.to_string(),
                    connection_id: connection_id.to_string(),
                    subscription_id: subscription_id.to_string(),
                    browser_id: browser_id.to_string(),
                    lease_epoch: existing.lease_epoch,
                    expires_at: now + SUBSCRIPTION_TTL,
                };
                guard.insert(browser_id.to_string(), renewed.clone());
                return Ok(renewed);
            }
            return Err(DriverClaimError::DriverBusy);
        }

        // A single subscription is bound to one tab; reject rebinding it to another tab while active.
        if guard
            .values()
            .any(|existing| existing.subscription_id == subscription_id)
        {
            return Err(DriverClaimError::DriverBusy);
        }

        if guard.len() >= MAX_GLOBAL_DRIVERS {
            return Err(DriverClaimError::DriverBusy);
        }

        let service_floor = self.service_broker.lock().as_ref().map(|b| b.epoch_floor());
        if let Some(floor) = service_floor {
            self.epoch_counter.fetch_max(floor, Ordering::SeqCst);
        }
        let next_epoch = self.epoch_counter.fetch_add(1, Ordering::SeqCst);
        let new_lease = DriverLease {
            device_id: device_id.to_string(),
            connection_id: connection_id.to_string(),
            subscription_id: subscription_id.to_string(),
            browser_id: browser_id.to_string(),
            lease_epoch: next_epoch,
            expires_at: now + SUBSCRIPTION_TTL,
        };
        guard.insert(browser_id.to_string(), new_lease.clone());
        Ok(new_lease)
    }

    pub fn refresh_lease(
        &self,
        device_id: &str,
        connection_id: &str,
        subscription_id: &str,
        browser_id: &str,
        lease_epoch: u64,
        now: Instant,
    ) -> Result<Instant, String> {
        let mut guard = self.current_lease.lock();
        if let Some(existing) = guard.get_mut(browser_id) {
            if existing.device_id == device_id
                && existing.connection_id == connection_id
                && existing.subscription_id == subscription_id
                && existing.browser_id == browser_id
                && existing.lease_epoch == lease_epoch
                && now < existing.expires_at
            {
                let new_expiry = now + SUBSCRIPTION_TTL;
                existing.expires_at = new_expiry;
                return Ok(new_expiry);
            }
        }
        Err("Driver lease expired or invalid".to_string())
    }

    pub fn release_driver(
        &self,
        device_id: &str,
        connection_id: &str,
        subscription_id: &str,
        browser_id: &str,
        lease_epoch: u64,
    ) -> bool {
        let mut guard = self.current_lease.lock();
        let matches = guard.get(browser_id).is_some_and(|existing| {
            existing.device_id == device_id
                && existing.connection_id == connection_id
                && existing.subscription_id == subscription_id
                && existing.browser_id == browser_id
                && existing.lease_epoch == lease_epoch
        });
        if matches {
            guard.remove(browser_id);
            return true;
        }
        false
    }

    pub fn is_active_driver(
        &self,
        device_id: &str,
        connection_id: &str,
        subscription_id: &str,
        browser_id: &str,
        lease_epoch: u64,
        now: Instant,
    ) -> bool {
        let guard = self.current_lease.lock();
        guard.get(browser_id).is_some_and(|existing| {
            existing.device_id == device_id
                && existing.connection_id == connection_id
                && existing.subscription_id == subscription_id
                && existing.browser_id == browser_id
                && existing.lease_epoch == lease_epoch
                && now < existing.expires_at
        })
    }

    /// Reclaims remote driver control for a single tab.
    pub fn reclaim_desktop(&self, browser_id: &str) -> Option<DriverLease> {
        let mut guard = self.current_lease.lock();
        let lease = guard.remove(browser_id);
        self.epoch_counter.fetch_add(1, Ordering::SeqCst);
        if let Some(ref l) = lease {
            let _ = self.reclaim_tx.send(l.browser_id.clone());
        }
        lease
    }

    /// Reclaims remote driver control across every active tab.
    pub fn reclaim_desktop_all(&self) -> Vec<DriverLease> {
        let mut guard = self.current_lease.lock();
        let leases: Vec<DriverLease> = guard.drain().map(|(_, lease)| lease).collect();
        self.epoch_counter.fetch_add(1, Ordering::SeqCst);
        for lease in &leases {
            let _ = self.reclaim_tx.send(lease.browser_id.clone());
        }
        leases
    }

    pub fn active_leases(&self, now: Instant) -> Vec<DriverLease> {
        let guard = self.current_lease.lock();
        guard
            .values()
            .filter(|lease| now < lease.expires_at)
            .cloned()
            .collect()
    }
}

pub struct SubscriberQueue {
    pub subscription_id: String,
    pub stream_id: u32,
    pub unacked_seq: Option<u32>,
    pub unacked_sent_at: Option<Instant>,
    pub pending_frame: Option<(u32, Vec<u8>)>,
    pub is_closed: bool,
}

impl SubscriberQueue {
    pub fn new(subscription_id: String, stream_id: u32) -> Self {
        Self {
            subscription_id,
            stream_id,
            unacked_seq: None,
            unacked_sent_at: None,
            pending_frame: None,
            is_closed: false,
        }
    }

    pub fn enqueue_frame(
        &mut self,
        seq: u32,
        frame_bytes: Vec<u8>,
        now: Instant,
    ) -> AdmissionOutcome {
        if self.is_closed {
            return AdmissionOutcome::Closed;
        }

        if self.unacked_seq.is_none() {
            self.unacked_seq = Some(seq);
            self.unacked_sent_at = Some(now);
            AdmissionOutcome::Admit(frame_bytes)
        } else {
            // Latest-only pending slot: overwrites previous pending frame
            self.pending_frame = Some((seq, frame_bytes));
            AdmissionOutcome::Backpressured("Pending slot replaced with latest frame".to_string())
        }
    }

    pub fn acknowledge_frame(
        &mut self,
        stream_id: u32,
        seq: u32,
        now: Instant,
    ) -> Option<(u32, Vec<u8>)> {
        if self.stream_id != stream_id {
            return None;
        }
        if self.unacked_seq == Some(seq) {
            self.unacked_seq = None;
            self.unacked_sent_at = None;
            if let Some((next_seq, next_bytes)) = self.pending_frame.take() {
                self.unacked_seq = Some(next_seq);
                self.unacked_sent_at = Some(now);
                return Some((next_seq, next_bytes));
            }
        }
        None
    }

    pub fn is_ack_stalled(&self, now: Instant) -> bool {
        match self.unacked_sent_at {
            Some(sent_at) => now.saturating_duration_since(sent_at) > ACK_PROGRESS_DEADLINE,
            None => false, // Idle is not stalled
        }
    }

    pub fn close(&mut self) {
        self.is_closed = true;
        self.pending_frame = None;
    }
}

pub struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
    rate_per_sec: f64,
    capacity: f64,
}

impl TokenBucket {
    pub fn new(rate_per_sec: f64, capacity: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            last_refill: now,
            rate_per_sec,
            capacity,
        }
    }

    pub fn try_consume(&mut self, count: f64, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate_per_sec).min(self.capacity);
        self.last_refill = now;

        if self.tokens >= count {
            self.tokens -= count;
            true
        } else {
            false
        }
    }
}

pub struct DeviceRateLimiter {
    commands: Mutex<TokenBucket>,
    viewer_controls: Mutex<TokenBucket>,
    claims: Mutex<TokenBucket>,
    evals: Mutex<TokenBucket>,
}

impl DeviceRateLimiter {
    pub fn new(now: Instant) -> Self {
        Self {
            commands: Mutex::new(TokenBucket::new(
                COMMAND_RATE_LIMIT_PER_SEC,
                COMMAND_BURST_MAX,
                now,
            )),
            viewer_controls: Mutex::new(TokenBucket::new(
                COMMAND_RATE_LIMIT_PER_SEC,
                COMMAND_BURST_MAX,
                now,
            )),
            claims: Mutex::new(TokenBucket::new(
                CLAIM_RATE_LIMIT_PER_SEC,
                CLAIM_BURST_MAX,
                now,
            )),
            evals: Mutex::new(TokenBucket::new(
                EVAL_RATE_LIMIT_PER_SEC,
                EVAL_BURST_MAX,
                now,
            )),
        }
    }

    pub fn check_command(&self, now: Instant) -> bool {
        self.commands.lock().try_consume(1.0, now)
    }

    pub fn check_viewer_control(&self, now: Instant) -> bool {
        self.viewer_controls.lock().try_consume(1.0, now)
    }

    pub fn check_claim(&self, now: Instant) -> bool {
        self.claims.lock().try_consume(1.0, now)
    }

    pub fn check_eval(&self, now: Instant) -> bool {
        self.evals.lock().try_consume(1.0, now)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ViewerKey {
    device_id: String,
    viewer_instance_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ViewerEntry {
    key: ViewerKey,
    paused: bool,
    stalled: bool,
}

pub struct AdmissionController {
    pub broker: Arc<DriverBroker>,
    viewers: Mutex<HashMap<String, HashMap<String, ViewerEntry>>>, // browser_id -> (subscription_id -> ViewerEntry)
    captured_browsers: Mutex<HashSet<String>>,
    limiters: Mutex<HashMap<String, Arc<DeviceRateLimiter>>>,
    /// Broadcasts `(browser_id, capturing)` whenever the owned-viewer count for a
    /// browser crosses zero, so capture never outlives its last accepted viewer (R4-6).
    capture_tx: tokio::sync::broadcast::Sender<(String, bool)>,
    /// Authoritative sharing publisher shared by every socket on this gateway (R4-5).
    sharing: Arc<crate::remote::browser_ws::SharingRegistry>,
    mapped_service_subs: Mutex<HashMap<String, String>>,
    eligibility_hook: parking_lot::RwLock<Option<ViewerEligibilityHook>>,
}

pub type ViewerEligibilityHook = Arc<dyn Fn(&str, &str, bool, bool) + Send + Sync>;

impl Default for AdmissionController {
    fn default() -> Self {
        Self::new()
    }
}

impl AdmissionController {
    pub fn new() -> Self {
        let (capture_tx, _) = tokio::sync::broadcast::channel(CAPTURE_CHANNEL_CAPACITY);
        let ctrl = Self {
            broker: Arc::new(DriverBroker::new()),
            viewers: Mutex::new(HashMap::new()),
            captured_browsers: Mutex::new(HashSet::new()),
            limiters: Mutex::new(HashMap::new()),
            capture_tx,
            sharing: Arc::new(crate::remote::browser_ws::SharingRegistry::new()),
            mapped_service_subs: Mutex::new(HashMap::new()),
            eligibility_hook: parking_lot::RwLock::new(None),
        };
        if let Some(service) = crate::browser::remote_service::get_active_service() {
            ctrl.connect_remote_service(service);
        }
        ctrl
    }

    pub fn register_service_subscription(&self, admission_sub: &str, service_sub: &str) {
        let mut map = self.mapped_service_subs.lock();
        map.insert(admission_sub.to_string(), service_sub.to_string());
        map.insert(service_sub.to_string(), service_sub.to_string());
    }

    pub fn set_eligibility_hook(&self, hook: ViewerEligibilityHook) {
        *self.eligibility_hook.write() = Some(hook);
    }

    pub fn has_eligibility_hook(&self) -> bool {
        self.eligibility_hook.read().is_some()
    }

    pub fn ensure_connected_remote_service(&self) {
        if !self.has_eligibility_hook() {
            if let Some(service) = crate::browser::remote_service::get_active_service() {
                self.connect_remote_service(service);
            }
        }
    }

    pub fn connect_remote_service(
        &self,
        service: Arc<crate::browser::remote_service::BrowserRemoteService>,
    ) {
        self.broker
            .attach_service_broker(Arc::clone(service.driver_broker()));
        self.set_eligibility_hook(Arc::new(
            move |browser_id, service_sub_id, paused, stalled| {
                service.set_viewer_paused(browser_id, service_sub_id, paused);
                service.set_viewer_stalled(browser_id, service_sub_id, stalled);
            },
        ));
    }

    /// The gateway-wide sharing publisher every browser socket reports through (R4-5).
    pub fn sharing_registry(&self) -> Arc<crate::remote::browser_ws::SharingRegistry> {
        Arc::clone(&self.sharing)
    }

    /// Subscribes to capture-lifecycle transitions (R4-6).
    pub fn subscribe_capture(&self) -> tokio::sync::broadcast::Receiver<(String, bool)> {
        self.capture_tx.subscribe()
    }

    pub fn get_device_limiter(&self, device_id: &str, now: Instant) -> Arc<DeviceRateLimiter> {
        let mut map = self.limiters.lock();
        map.entry(device_id.to_string())
            .or_insert_with(|| Arc::new(DeviceRateLimiter::new(now)))
            .clone()
    }

    pub fn try_subscribe(
        &self,
        browser_id: &str,
        subscription_id: &str,
        device_id: &str,
        viewer_instance_id: &str,
    ) -> Result<(), String> {
        let mut captured = self.captured_browsers.lock();
        let mut viewers_map = self.viewers.lock();

        if !captured.contains(browser_id) {
            if captured.len() >= MAX_CAPTURED_BROWSERS {
                return Err(format!(
                    "Capturing browser limit ({}) exceeded",
                    MAX_CAPTURED_BROWSERS
                ));
            }
            captured.insert(browser_id.to_string());
        }

        let browser_viewers = viewers_map.entry(browser_id.to_string()).or_default();
        let key = ViewerKey {
            device_id: device_id.to_string(),
            viewer_instance_id: viewer_instance_id.to_string(),
        };

        // Same (device_id, viewer_instance_id) replaces previous viewer on this browser
        let mut to_replace = None;
        for (sub_id, existing_entry) in browser_viewers.iter() {
            if existing_entry.key == key {
                to_replace = Some(sub_id.clone());
                break;
            }
        }
        if let Some(old_sub) = to_replace {
            browser_viewers.remove(&old_sub);
            self.forget_service_subscription(&old_sub);
        } else if browser_viewers.len() >= MAX_VIEWERS_PER_BROWSER {
            return Err(format!(
                "Max viewers per browser ({}) exceeded",
                MAX_VIEWERS_PER_BROWSER
            ));
        }

        let was_capturing = browser_viewers.values().any(|v| !v.paused && !v.stalled);
        browser_viewers.insert(
            subscription_id.to_string(),
            ViewerEntry {
                key,
                paused: false,
                stalled: false,
            },
        );
        let now_capturing = browser_viewers.values().any(|v| !v.paused && !v.stalled);
        if !was_capturing && now_capturing {
            let _ = self.capture_tx.send((browser_id.to_string(), true));
        }
        drop(viewers_map);
        drop(captured);
        Ok(())
    }

    pub fn unsubscribe(&self, browser_id: &str, subscription_id: &str) {
        let mut captured = self.captured_browsers.lock();
        let mut viewers_map = self.viewers.lock();

        let mut halted = false;
        if let Some(browser_viewers) = viewers_map.get_mut(browser_id) {
            let was_capturing = browser_viewers.values().any(|v| !v.paused && !v.stalled);
            browser_viewers.remove(subscription_id);
            if browser_viewers.is_empty() {
                viewers_map.remove(browser_id);
                captured.remove(browser_id);
                if was_capturing {
                    halted = true;
                }
            } else {
                let now_capturing = browser_viewers.values().any(|v| !v.paused && !v.stalled);
                if was_capturing && !now_capturing {
                    halted = true;
                }
            }
        }
        // The last owned viewer leaving halts capture: a producer must never keep
        // running with zero viewers (R4-6).
        // Send while holding `viewers_map` so capture transitions cannot be reordered.
        if halted {
            let _ = self.capture_tx.send((browser_id.to_string(), false));
        }
        drop(viewers_map);
        drop(captured);
        self.forget_service_subscription(subscription_id);
    }

    /// Drops both mapping keys registered for an admission subscription: the admission key and
    /// the service key it points at (A2).
    fn forget_service_subscription(&self, admission_sub: &str) {
        let mut map = self.mapped_service_subs.lock();
        if let Some(service_sub) = map.remove(admission_sub) {
            map.remove(&service_sub);
        }
    }

    #[cfg(test)]
    fn mapped_service_sub_count(&self) -> usize {
        self.mapped_service_subs.lock().len()
    }

    pub fn should_capture(&self, browser_id: &str) -> bool {
        let viewers_map = self.viewers.lock();
        if let Some(browser_viewers) = viewers_map.get(browser_id) {
            browser_viewers.values().any(|v| !v.paused && !v.stalled)
        } else {
            false
        }
    }

    pub fn set_viewer_paused(&self, browser_id: &str, subscription_id: &str, paused: bool) {
        let mut viewers_map = self.viewers.lock();
        let mut stalled = false;
        let mut found = false;
        if let Some(browser_viewers) = viewers_map.get_mut(browser_id) {
            let was_capturing = browser_viewers.values().any(|v| !v.paused && !v.stalled);
            let target_sub = if browser_viewers.contains_key(subscription_id) {
                Some(subscription_id.to_string())
            } else {
                self.mapped_service_subs
                    .lock()
                    .iter()
                    .find(|(_, svc)| svc.as_str() == subscription_id)
                    .map(|(adm, _)| adm.clone())
            };
            if let Some(ref sub) = target_sub {
                if let Some(entry) = browser_viewers.get_mut(sub) {
                    entry.paused = paused;
                    stalled = entry.stalled;
                    found = true;
                }
            }
            let now_capturing = browser_viewers.values().any(|v| !v.paused && !v.stalled);
            if was_capturing != now_capturing {
                let _ = self
                    .capture_tx
                    .send((browser_id.to_string(), now_capturing));
            }
            drop(viewers_map);
        }
        if found {
            if self.eligibility_hook.read().is_none() {
                if let Some(service) = crate::browser::remote_service::get_active_service() {
                    self.connect_remote_service(service);
                }
            }
            let mapped_sub = self
                .mapped_service_subs
                .lock()
                .get(subscription_id)
                .cloned()
                .unwrap_or_else(|| subscription_id.to_string());
            if let Some(hook) = self.eligibility_hook.read().as_ref() {
                hook(browser_id, &mapped_sub, paused, stalled);
            }
        }
    }

    pub fn set_viewer_stalled(&self, browser_id: &str, subscription_id: &str, stalled: bool) {
        let mut viewers_map = self.viewers.lock();
        let mut paused = false;
        let mut found = false;
        if let Some(browser_viewers) = viewers_map.get_mut(browser_id) {
            let was_capturing = browser_viewers.values().any(|v| !v.paused && !v.stalled);
            let target_sub = if browser_viewers.contains_key(subscription_id) {
                Some(subscription_id.to_string())
            } else {
                self.mapped_service_subs
                    .lock()
                    .iter()
                    .find(|(_, svc)| svc.as_str() == subscription_id)
                    .map(|(adm, _)| adm.clone())
            };
            if let Some(ref sub) = target_sub {
                if let Some(entry) = browser_viewers.get_mut(sub) {
                    if entry.stalled == stalled {
                        return;
                    }
                    entry.stalled = stalled;
                    paused = entry.paused;
                    found = true;
                }
            }
            let now_capturing = browser_viewers.values().any(|v| !v.paused && !v.stalled);
            if was_capturing != now_capturing {
                let _ = self
                    .capture_tx
                    .send((browser_id.to_string(), now_capturing));
            }
            drop(viewers_map);
        }
        if found {
            if self.eligibility_hook.read().is_none() {
                if let Some(service) = crate::browser::remote_service::get_active_service() {
                    self.connect_remote_service(service);
                }
            }
            let mapped_sub = self
                .mapped_service_subs
                .lock()
                .get(subscription_id)
                .cloned()
                .unwrap_or_else(|| subscription_id.to_string());
            if let Some(hook) = self.eligibility_hook.read().as_ref() {
                hook(browser_id, &mapped_sub, paused, stalled);
            }
        }
    }

    pub fn reclaim_desktop(&self, browser_id: &str) -> Option<DriverLease> {
        let lease = self.broker.reclaim_desktop(browser_id);
        if let Some(ref l) = lease {
            self.sharing.driver_released(&l.connection_id);
        }
        lease
    }

    pub fn reclaim_desktop_all(&self) -> Vec<DriverLease> {
        let leases = self.broker.reclaim_desktop_all();
        for lease in &leases {
            self.sharing.driver_released(&lease.connection_id);
        }
        leases
    }

    pub fn subscribe_reclaim(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.broker.subscribe_reclaim()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn test_viewer_and_driver_budget_concurrency() {
        let broker = DriverBroker::new();
        let now = Instant::now();

        let lease1 = broker
            .claim_driver("dev1", "conn1", "sub1", "b1", now)
            .unwrap();
        assert_eq!(lease1.device_id, "dev1");
        assert_eq!(lease1.lease_epoch, 1);

        // Second driver claim from another device on the SAME tab must fail with busy
        assert_eq!(
            broker.claim_driver("dev2", "conn2", "sub2", "b1", now),
            Err(DriverClaimError::DriverBusy)
        );

        // Second device claiming a DIFFERENT tab succeeds concurrently
        let lease2 = broker
            .claim_driver("dev2", "conn2", "sub2", "b2", now)
            .unwrap();
        assert_eq!(lease2.device_id, "dev2");
        assert_eq!(lease2.browser_id, "b2");
        assert_eq!(lease2.lease_epoch, 2);

        // Same device and subscription renews the lease in place
        let lease_renewed = broker
            .claim_driver("dev1", "conn1", "sub1", "b1", now)
            .unwrap();
        assert_eq!(lease_renewed.lease_epoch, 1);

        // Controller concurrency checks (max 4 viewers per browser, max 4 captured browsers)
        let ctrl = AdmissionController::new();
        for i in 1..=MAX_VIEWERS_PER_BROWSER {
            assert!(ctrl
                .try_subscribe(
                    "b1",
                    &format!("sub{i}"),
                    &format!("dev{i}"),
                    &format!("v{i}")
                )
                .is_ok());
        }

        // 5th viewer on b1 must fail
        assert!(ctrl.try_subscribe("b1", "sub5", "dev5", "v5").is_err());

        // Browsers b2, b3, b4 can all be captured concurrently (MAX_CAPTURED_BROWSERS = 4)
        for i in 2..=MAX_CAPTURED_BROWSERS {
            assert!(ctrl
                .try_subscribe(
                    &format!("b{i}"),
                    &format!("sub-b{i}"),
                    &format!("dev-b{i}"),
                    &format!("v-b{i}"),
                )
                .is_ok());
        }

        // Attempting to capture a 5th browser must fail
        assert!(ctrl
            .try_subscribe("b5", "sub-b5", "dev-b5", "v-b5")
            .is_err());

        // Same viewer reconnects -> succeeds and replaces old even at max viewers
        assert!(ctrl
            .try_subscribe("b1", "sub-reconnect", "dev1", "v1")
            .is_ok());
    }

    #[test]
    fn test_latest_only_subscriber_queue_slow_viewer_isolation() {
        let mut queue = SubscriberQueue::new("sub1".into(), 1);
        let now = Instant::now();

        // 1st frame enqueued: immediately admitted to in-flight
        let res1 = queue.enqueue_frame(1, vec![1, 2, 3], now);
        assert_eq!(res1, AdmissionOutcome::Admit(vec![1, 2, 3]));
        assert_eq!(queue.unacked_seq, Some(1));

        // 2nd frame enqueued while 1st is unacked: placed in pending slot (backpressured)
        let res2 = queue.enqueue_frame(2, vec![4, 5, 6], now);
        assert!(matches!(res2, AdmissionOutcome::Backpressured(_)));
        assert_eq!(queue.pending_frame.as_ref().map(|(s, _)| *s), Some(2));

        // 3rd frame enqueued: replaces pending slot (latest-only!), sequence 2 is discarded
        let res3 = queue.enqueue_frame(3, vec![7, 8, 9], now);
        assert!(matches!(res3, AdmissionOutcome::Backpressured(_)));
        assert_eq!(queue.pending_frame.as_ref().map(|(s, _)| *s), Some(3));

        // ACK arrives for frame 1: pending frame 3 moves to unacked and is returned for transmission!
        let next = queue.acknowledge_frame(1, 1, now).unwrap();
        assert_eq!(next.0, 3);
        assert_eq!(queue.unacked_seq, Some(3));
        assert!(queue.pending_frame.is_none());
    }

    #[test]
    fn test_ack_progress_deadline_only_when_unacked_frame_exists() {
        let mut queue = SubscriberQueue::new("sub1".into(), 1);
        let now = Instant::now();

        // Idle queue: NO unacked frame exists. Deadline must NEVER report stall!
        assert!(!queue.is_ack_stalled(now + Duration::from_secs(100)));

        // Frame sent at now
        queue.enqueue_frame(1, vec![1], now);
        // At 5 seconds: not stalled yet (deadline is 10s)
        assert!(!queue.is_ack_stalled(now + Duration::from_secs(5)));
        // At 11 seconds: unacked frame exists, stalled!
        assert!(queue.is_ack_stalled(now + Duration::from_secs(11)));

        // Once ACK arrives, back to idle: not stalled even in distant future
        queue.acknowledge_frame(1, 1, now + Duration::from_secs(5));
        assert!(!queue.is_ack_stalled(now + Duration::from_secs(100)));
    }

    #[test]
    fn test_rate_limiter_burst_and_recovery() {
        let now = Instant::now();
        let limiter = DeviceRateLimiter::new(now);

        // Command burst max is 40
        for _ in 0..40 {
            assert!(limiter.check_command(now));
        }
        // 41st command immediately fails
        assert!(!limiter.check_command(now));

        // After 1 second, 20 tokens replenished
        let later = now + Duration::from_secs(1);
        assert!(limiter.check_command(later));

        // Eval rate limit is 1/sec
        assert!(limiter.check_eval(now));
        assert!(!limiter.check_eval(now));
        assert!(limiter.check_eval(now + Duration::from_secs(1)));
    }

    /// R4-6: capture ownership follows owned viewer subscriptions exactly. The last
    /// teardown halts capture; a producer must never run with zero viewers.
    #[tokio::test]
    async fn test_r4_6_capture_lifecycle_follows_owned_viewers_only() {
        let ctrl = AdmissionController::new();
        let mut capture_rx = ctrl.subscribe_capture();

        // No subscription yet: nothing is captured, so attaching a receiver alone
        // can never pin a viewer slot.
        assert!(!ctrl.should_capture("b1"));

        ctrl.try_subscribe("b1", "sub1", "dev1", "v1").unwrap();
        assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), true));
        assert!(ctrl.should_capture("b1"));

        // A second viewer does not re-signal: capture is already running.
        ctrl.try_subscribe("b1", "sub2", "dev2", "v2").unwrap();
        ctrl.unsubscribe("b1", "sub2");
        assert!(
            ctrl.should_capture("b1"),
            "capture continues while an owned viewer remains"
        );

        // The last owned viewer leaving halts capture and frees the browser slot.
        ctrl.unsubscribe("b1", "sub1");
        assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), false));
        assert!(
            !ctrl.should_capture("b1"),
            "capture must halt when the last viewer tears down"
        );

        // The freed capture slot is reusable: no leaked ownership from the old socket.
        ctrl.try_subscribe("b2", "sub3", "dev3", "v3").unwrap();
        assert_eq!(capture_rx.recv().await.unwrap(), ("b2".to_string(), true));
        assert!(ctrl.should_capture("b2"));
    }

    #[tokio::test]
    async fn test_driver_tuple_binding_and_reclaim_broadcast() {
        let broker = DriverBroker::new();
        let mut reclaim_rx = broker.subscribe_reclaim();
        let now = Instant::now();

        let lease = broker
            .claim_driver("dev1", "conn1", "sub1", "b1", now)
            .unwrap();
        assert_eq!(lease.lease_epoch, 1);

        // Exact tuple matches
        assert!(broker.is_active_driver("dev1", "conn1", "sub1", "b1", 1, now));

        // Mismatched device_id
        assert!(!broker.is_active_driver("dev2", "conn1", "sub1", "b1", 1, now));
        // Mismatched connection_id
        assert!(!broker.is_active_driver("dev1", "conn2", "sub1", "b1", 1, now));
        // Mismatched subscription_id
        assert!(!broker.is_active_driver("dev1", "conn1", "sub2", "b1", 1, now));
        // Mismatched browser_id
        assert!(!broker.is_active_driver("dev1", "conn1", "sub1", "b2", 1, now));
        // Mismatched epoch
        assert!(!broker.is_active_driver("dev1", "conn1", "sub1", "b1", 2, now));

        // Claim a second tab concurrently so per-tab reclaim leaves it untouched
        let lease2 = broker
            .claim_driver("dev2", "conn2", "sub2", "b2", now)
            .unwrap();
        assert_eq!(lease2.lease_epoch, 2);

        // Per-tab reclaim broadcasts only b1 and leaves b2 active
        let reclaimed = broker.reclaim_desktop("b1");
        assert!(reclaimed.is_some());
        assert_eq!(reclaimed.unwrap().browser_id, "b1");

        let broadcast_id = reclaim_rx.recv().await.unwrap();
        assert_eq!(broadcast_id, "b1");

        // After per-tab reclaim, b1 is inactive while b2 remains active
        assert!(!broker.is_active_driver("dev1", "conn1", "sub1", "b1", 1, now));
        assert!(broker.is_active_driver("dev2", "conn2", "sub2", "b2", 2, now));

        // Reclaim-all clears remaining tabs and broadcasts their browser_ids
        let reclaimed_all = broker.reclaim_desktop_all();
        assert_eq!(reclaimed_all.len(), 1);
        assert_eq!(reclaimed_all[0].browser_id, "b2");
        assert_eq!(reclaim_rx.recv().await.unwrap(), "b2");
        assert!(!broker.is_active_driver("dev2", "conn2", "sub2", "b2", 2, now));
    }

    #[tokio::test]
    async fn test_r5_12_pause_and_ack_stall_control_capture_and_mapped_eligibility() {
        let ctrl = AdmissionController::new();
        let mut capture_rx = ctrl.subscribe_capture();

        let recorded_hooks = Arc::new(std::sync::Mutex::new(
            Vec::<(String, String, bool, bool)>::new(),
        ));
        let hooks_clone = Arc::clone(&recorded_hooks);
        ctrl.set_eligibility_hook(Arc::new(move |b, s, paused, stalled| {
            hooks_clone
                .lock()
                .unwrap()
                .push((b.to_string(), s.to_string(), paused, stalled));
        }));

        ctrl.try_subscribe("b1", "sub-adm-1", "dev1", "v1").unwrap();
        ctrl.register_service_subscription("sub-adm-1", "sub-svc-1");
        assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), true));
        assert!(ctrl.should_capture("b1"));

        // 1. Pause viewer -> capture halts, eligibility hook called with mapped service sub ID
        ctrl.set_viewer_paused("b1", "sub-adm-1", true);
        assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), false));
        assert!(
            !ctrl.should_capture("b1"),
            "paused viewer must halt capture"
        );
        {
            let hooks = recorded_hooks.lock().unwrap();
            assert_eq!(
                hooks.last(),
                Some(&("b1".into(), "sub-svc-1".into(), true, false))
            );
        }

        // 2. Resume viewer -> capture resumes
        ctrl.set_viewer_paused("b1", "sub-adm-1", false);
        assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), true));
        assert!(
            ctrl.should_capture("b1"),
            "resumed viewer must restore capture"
        );
        {
            let hooks = recorded_hooks.lock().unwrap();
            assert_eq!(
                hooks.last(),
                Some(&("b1".into(), "sub-svc-1".into(), false, false))
            );
        }

        // 3. ACK stall -> capture halts, eligibility hook called with stalled=true
        ctrl.set_viewer_stalled("b1", "sub-adm-1", true);
        assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), false));
        assert!(
            !ctrl.should_capture("b1"),
            "stalled viewer must halt capture"
        );
        {
            let hooks = recorded_hooks.lock().unwrap();
            assert_eq!(
                hooks.last(),
                Some(&("b1".into(), "sub-svc-1".into(), false, true))
            );
        }

        // 4. ACK arrives -> stall cleared, capture resumes
        ctrl.set_viewer_stalled("b1", "sub-adm-1", false);
        assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), true));
        assert!(ctrl.should_capture("b1"));
        {
            let hooks = recorded_hooks.lock().unwrap();
            assert_eq!(
                hooks.last(),
                Some(&("b1".into(), "sub-svc-1".into(), false, false))
            );
        }
    }

    #[tokio::test]
    async fn test_r5_5_sharing_registry_forwards_live_changes_with_dto() {
        let registry = crate::remote::browser_ws::SharingRegistry::new();
        let received = Arc::new(std::sync::Mutex::new(Vec::<
            crate::browser::remote_bridge_protocol::BrowserSharingState,
        >::new()));
        let rec_clone = Arc::clone(&received);
        registry.set_listener(Arc::new(
            move |dto: &crate::browser::remote_bridge_protocol::BrowserSharingState| {
                rec_clone.lock().unwrap().push(dto.clone());
            },
        ));

        // 1. Viewer admitted -> Viewing
        registry.viewer_admitted("conn1", "dev1");
        {
            let rec = received.lock().unwrap();
            assert_eq!(rec.len(), 1);
            assert_eq!(rec[0].r#type, "browserSharingState");
            assert!(rec[0].is_sharing);
            assert_eq!(rec[0].active_sessions_count, 1);
            assert_eq!(
                rec[0].driver_status,
                crate::browser::remote_bridge_protocol::BrowserSharingDriverStatus::Viewing
            );
        }

        // 2. Driver claimed -> Driving
        registry.driver_claimed("conn1", "dev1");
        {
            let rec = received.lock().unwrap();
            assert_eq!(rec.len(), 2);
            assert_eq!(
                rec[1].driver_status,
                crate::browser::remote_bridge_protocol::BrowserSharingDriverStatus::Driving
            );
            assert_eq!(rec[1].driver_device_id.as_deref(), Some("dev1"));
        }

        // 3. Driver released -> Viewing
        registry.driver_released("conn1");
        {
            let rec = received.lock().unwrap();
            assert_eq!(rec.len(), 3);
            assert_eq!(
                rec[2].driver_status,
                crate::browser::remote_bridge_protocol::BrowserSharingDriverStatus::Viewing
            );
            assert_eq!(rec[2].driver_device_id, None);
        }

        // 4. Viewer removed -> Idle
        registry.viewer_removed("conn1");
        {
            let rec = received.lock().unwrap();
            assert_eq!(rec.len(), 4);
            assert!(!rec[3].is_sharing);
            assert_eq!(rec[3].active_sessions_count, 0);
            assert_eq!(
                rec[3].driver_status,
                crate::browser::remote_bridge_protocol::BrowserSharingDriverStatus::Idle
            );
        }
    }

    #[tokio::test]
    async fn test_r6_9_viewer_pause_and_ack_stall_reaches_remote_service_via_admission() {
        use crate::browser::model::CreateBrowserRequest;
        use crate::browser::remote_driver::RemoteDriverBroker;
        use crate::browser::remote_service::BrowserRemoteService;
        use crate::browser::BrowserManager;

        let manager = BrowserManager::new();
        let broker = Arc::new(RemoteDriverBroker::new());
        let service = Arc::new(BrowserRemoteService::new(manager.clone(), broker));

        manager
            .register_session(CreateBrowserRequest {
                browser_id: Some("b-r69".into()),
                workspace_id: Some("ws-1".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();

        let service_sub = service.subscribe("b-r69", "dev1", "view1").unwrap();

        let ctrl = AdmissionController::new();
        ctrl.connect_remote_service(service.clone());
        ctrl.try_subscribe("b-r69", "sub-adm-r69", "dev1", "view1")
            .unwrap();
        ctrl.register_service_subscription("sub-adm-r69", &service_sub);

        // Verify initial state in service
        let initial_viewer = service.get_viewer_info("b-r69", &service_sub).unwrap();
        assert!(!initial_viewer.paused);
        assert!(!initial_viewer.stalled);

        // Pause through admission
        ctrl.set_viewer_paused("b-r69", "sub-adm-r69", true);
        let paused_viewer = service.get_viewer_info("b-r69", &service_sub).unwrap();
        assert!(
            paused_viewer.paused,
            "Viewer pause must reach BrowserRemoteService"
        );

        // Stall through admission
        ctrl.set_viewer_stalled("b-r69", "sub-adm-r69", true);
        let stalled_viewer = service.get_viewer_info("b-r69", &service_sub).unwrap();
        assert!(
            stalled_viewer.stalled,
            "Viewer stall must reach BrowserRemoteService"
        );

        // Resume through admission
        ctrl.set_viewer_paused("b-r69", "sub-adm-r69", false);
        let resumed_viewer = service.get_viewer_info("b-r69", &service_sub).unwrap();
        assert!(
            !resumed_viewer.paused,
            "Viewer resume must reach BrowserRemoteService"
        );

        // Clear stall through admission
        ctrl.set_viewer_stalled("b-r69", "sub-adm-r69", false);
        let unstalled_viewer = service.get_viewer_info("b-r69", &service_sub).unwrap();
        assert!(
            !unstalled_viewer.stalled,
            "Viewer stall clear must reach BrowserRemoteService"
        );
    }

    /// A9: after per-tab or global desktop reclaim on both brokers, the first gateway claim must
    /// carry an epoch the service broker accepts, and out-of-order claims across distinct tabs must
    /// both succeed without weakening the epoch fence.
    #[test]
    fn test_a9_first_claim_after_reclaim_clears_the_service_epoch_floor() {
        use crate::browser::remote_driver::RemoteDriverBroker;
        use crate::browser::remote_service::BrowserRemoteService;
        use crate::browser::BrowserManager;

        let service_broker = Arc::new(RemoteDriverBroker::new());
        let service = Arc::new(BrowserRemoteService::new(
            BrowserManager::new(),
            Arc::clone(&service_broker),
        ));
        let ctrl = AdmissionController::new();
        ctrl.connect_remote_service(service);

        // `cmd_browser_remote_reclaim` reclaims on both brokers.
        ctrl.reclaim_desktop_all();
        service_broker.desktop_reclaim_all();

        let now = Instant::now();
        let lease_b1 = ctrl
            .broker
            .claim_driver("dev1", "conn1", "sub1", "b1", now)
            .unwrap();
        let lease_b2 = ctrl
            .broker
            .claim_driver("dev2", "conn2", "sub2", "b2", now)
            .unwrap();
        assert!(lease_b2.lease_epoch > lease_b1.lease_epoch);

        // Deliver b2 (newer epoch) to service broker BEFORE b1 (older epoch): both must succeed!
        service_broker
            .claim_with_epoch("dev2", "conn2", "sub2", "b2", true, lease_b2.lease_epoch)
            .expect("newer epoch on b2 succeeds");
        service_broker
            .claim_with_epoch("dev1", "conn1", "sub1", "b1", true, lease_b1.lease_epoch)
            .expect("older epoch on b1 arriving out of order must still succeed");

        // Per-tab reclaim on b1 advances b1's floor while leaving b2 active; the next b1 claim
        // adopts the service broker's floor and succeeds.
        ctrl.reclaim_desktop("b1");
        service_broker.desktop_reclaim("b1");
        assert!(ctrl.broker.is_active_driver(
            "dev2",
            "conn2",
            "sub2",
            "b2",
            lease_b2.lease_epoch,
            now
        ));
        assert!(service_broker
            .validate_lease("b2", lease_b2.lease_epoch, "dev2", "conn2")
            .is_ok());

        let lease_b1_next = ctrl
            .broker
            .claim_driver("dev3", "conn3", "sub3", "b1", now)
            .unwrap();
        service_broker
            .claim_with_epoch(
                "dev3",
                "conn3",
                "sub3",
                "b1",
                true,
                lease_b1_next.lease_epoch,
            )
            .expect(
                "the first claim after a per-tab reclaim must not be stale on the service broker",
            );
    }

    /// A2: unsubscribing and replacing a viewer both drop the admission key and the service key.
    #[test]
    fn test_a2_unsubscribe_and_replacement_do_not_leak_service_mappings() {
        let ctrl = AdmissionController::new();
        ctrl.try_subscribe("b1", "adm-1", "dev1", "v1").unwrap();
        ctrl.register_service_subscription("adm-1", "svc-1");
        assert_eq!(ctrl.mapped_service_sub_count(), 2);

        ctrl.unsubscribe("b1", "adm-1");
        assert_eq!(
            ctrl.mapped_service_sub_count(),
            0,
            "unsubscribe must remove both mapping keys"
        );

        // Replacement: same (device, viewer instance) on the same browser.
        ctrl.try_subscribe("b1", "adm-2", "dev1", "v1").unwrap();
        ctrl.register_service_subscription("adm-2", "svc-2");
        ctrl.try_subscribe("b1", "adm-3", "dev1", "v1").unwrap();
        assert_eq!(
            ctrl.mapped_service_sub_count(),
            0,
            "a replaced viewer must not leave its mapping behind"
        );
    }

    /// A8: the busy refusal is a typed error whose wire code is `BROWSER_DRIVER_BUSY`.
    #[test]
    fn test_a8_busy_claim_is_a_typed_error() {
        let broker = DriverBroker::new();
        let now = Instant::now();
        broker
            .claim_driver("dev1", "conn1", "sub1", "b1", now)
            .unwrap();
        let err = broker
            .claim_driver("dev2", "conn2", "sub2", "b1", now)
            .unwrap_err();
        assert_eq!(err, DriverClaimError::DriverBusy);
        assert_eq!(String::from(err), "BROWSER_DRIVER_BUSY");
    }

    #[test]
    fn test_driver_claim_renewal_requires_all_four_identity_fields() {
        let broker = DriverBroker::new();
        let now = Instant::now();
        let initial = broker
            .claim_driver("dev1", "conn1", "sub1", "b1", now)
            .expect("initial claim");

        // Same device_id + subscription_id with different connection_id must be rejected.
        let diff_conn = broker.claim_driver("dev1", "conn2", "sub1", "b1", now);
        assert_eq!(diff_conn, Err(DriverClaimError::DriverBusy));

        // Same device_id + subscription_id with different browser_id must be rejected.
        let diff_browser = broker.claim_driver("dev1", "conn1", "sub1", "b2", now);
        assert_eq!(diff_browser, Err(DriverClaimError::DriverBusy));

        // Original lease identity must remain intact.
        assert!(broker.is_active_driver("dev1", "conn1", "sub1", "b1", initial.lease_epoch, now));

        // Exact 4-field match renews in place keeping the same lease_epoch.
        let renewed = broker
            .claim_driver("dev1", "conn1", "sub1", "b1", now + Duration::from_secs(5))
            .expect("same-owner renewal");
        assert_eq!(renewed.lease_epoch, initial.lease_epoch);
        assert_eq!(renewed.connection_id, "conn1");
        assert_eq!(renewed.browser_id, "b1");
    }

    /// Regression test for #72 (TLA+ BrowserAdmissionCapture: NoCaptureWithZeroViewersWhenQuiescent).
    /// Concurrent subscribe/unsubscribe/pause/stall transitions must serialize `capture_tx.send`
    /// under `viewers` lock so the receiver observes strictly alternating transitions matching
    /// the authoritative capture state and never ends with `producerCapturing = true` when idle.
    #[test]
    fn test_issue_72_capture_tx_transitions_are_serialized_under_lock() {
        let ctrl = Arc::new(AdmissionController::new());
        let mut capture_rx = ctrl.subscribe_capture();

        // Each round publishes at most 60 transitions (2 workers x 5 iterations x 6 calls) and is
        // drained before the next one, so the receiver never depends on keeping pace to not lag.
        const ROUNDS: usize = 8;
        const ITERATIONS: usize = 5;
        const _: () = assert!(2 * ITERATIONS * 6 <= CAPTURE_CHANNEL_CAPACITY);
        let mut last_state = false;
        let mut transitions = 0usize;
        for _ in 0..ROUNDS {
            let workers: Vec<_> = (0..2)
                .map(|idx| {
                    let ctrl = Arc::clone(&ctrl);
                    let sub_id = format!("sub-{idx}");
                    let dev_id = format!("dev-{idx}");
                    let viewer_id = format!("v-{idx}");
                    std::thread::spawn(move || {
                        for _ in 0..ITERATIONS {
                            let _ = ctrl.try_subscribe("b1", &sub_id, &dev_id, &viewer_id);
                            ctrl.set_viewer_paused("b1", &sub_id, true);
                            ctrl.set_viewer_paused("b1", &sub_id, false);
                            ctrl.set_viewer_stalled("b1", &sub_id, true);
                            ctrl.set_viewer_stalled("b1", &sub_id, false);
                            ctrl.unsubscribe("b1", &sub_id);
                        }
                    })
                })
                .collect();
            for w in workers {
                w.join().unwrap();
            }
            loop {
                match capture_rx.try_recv() {
                    Ok((browser_id, capturing)) => {
                        assert_eq!(browser_id, "b1");
                        assert_ne!(
                            capturing, last_state,
                            "capture_tx emitted duplicate/reordered state {capturing} after {last_state}"
                        );
                        last_state = capturing;
                        transitions += 1;
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                    Err(error) => panic!("capture receiver failed: {error}"),
                }
            }
        }

        // Ensure quiescent state with zero viewers.
        ctrl.unsubscribe("b1", "sub-0");
        ctrl.unsubscribe("b1", "sub-1");
        assert!(
            !ctrl.should_capture("b1"),
            "should_capture must be false with zero viewers"
        );
        assert!(
            transitions >= 2,
            "expected capture transitions to be observed"
        );
        assert!(
            !last_state,
            "last observed capture_tx state must be false when quiescent with zero viewers"
        );
    }

    #[test]
    fn test_budget_constants_match_single_canonical_source() {
        assert_eq!(MAX_GLOBAL_DRIVERS, 8);
        assert_eq!(MAX_CAPTURED_BROWSERS, 4);
        assert_eq!(MAX_CONCURRENT_CAPTURED_BROWSERS, 4);
        assert_eq!(MAX_VIEWERS_PER_BROWSER, 4);
        assert_eq!(
            MAX_GLOBAL_DRIVERS,
            crate::browser::remote_service::MAX_GLOBAL_DRIVERS
        );
        assert_eq!(
            MAX_CAPTURED_BROWSERS,
            crate::browser::remote_service::MAX_CONCURRENT_CAPTURED_BROWSERS
        );
        assert_eq!(
            MAX_VIEWERS_PER_BROWSER,
            crate::browser::remote_service::MAX_VIEWERS_PER_BROWSER
        );
        assert_eq!(CAPTURE_CHANNEL_CAPACITY, 64 * MAX_CAPTURED_BROWSERS);
    }

    #[test]
    fn test_driver_broker_allows_eight_concurrent_tabs_and_refuses_ninth() {
        let broker = DriverBroker::new();
        let now = Instant::now();
        let mut leases = Vec::new();
        for i in 0..MAX_GLOBAL_DRIVERS {
            let lease = broker
                .claim_driver(
                    &format!("dev-{i}"),
                    &format!("conn-{i}"),
                    &format!("sub-{i}"),
                    &format!("tab-{i}"),
                    now,
                )
                .expect("up to 8 concurrent tabs succeed");
            leases.push(lease);
        }
        assert_eq!(broker.active_leases(now).len(), MAX_GLOBAL_DRIVERS);

        // 9th concurrent tab is refused with DriverBusy
        assert_eq!(
            broker.claim_driver("dev-8", "conn-8", "sub-8", "tab-8", now),
            Err(DriverClaimError::DriverBusy)
        );

        // Releasing one tab frees a slot for the 9th
        assert!(broker.release_driver("dev-0", "conn-0", "sub-0", "tab-0", leases[0].lease_epoch));
        let ninth = broker
            .claim_driver("dev-8", "conn-8", "sub-8", "tab-8", now)
            .expect("9th tab succeeds after release");
        assert_eq!(ninth.browser_id, "tab-8");
        assert_eq!(broker.active_leases(now).len(), MAX_GLOBAL_DRIVERS);
    }

    #[test]
    fn test_multi_browser_capture_events_carry_browser_id_and_isolate_tabs() {
        let ctrl = AdmissionController::new();
        let mut capture_rx = ctrl.subscribe_capture();

        // Start capture on 4 distinct tabs simultaneously.
        for i in 1..=MAX_CAPTURED_BROWSERS {
            let tab = format!("tab-{i}");
            ctrl.try_subscribe(&tab, &format!("sub-{i}"), &format!("dev-{i}"), "v1")
                .expect("capture within MAX_CAPTURED_BROWSERS");
            assert_eq!(capture_rx.try_recv().unwrap(), (tab.clone(), true));
            assert!(ctrl.should_capture(&tab));
        }

        // Pause tab-2: only ("tab-2", false) is emitted; other 3 tabs stay capturing.
        ctrl.set_viewer_paused("tab-2", "sub-2", true);
        assert_eq!(capture_rx.try_recv().unwrap(), ("tab-2".to_string(), false));
        assert!(!ctrl.should_capture("tab-2"));
        assert!(ctrl.should_capture("tab-1"));
        assert!(ctrl.should_capture("tab-3"));
        assert!(ctrl.should_capture("tab-4"));

        // Resume tab-2 -> ("tab-2", true)
        ctrl.set_viewer_paused("tab-2", "sub-2", false);
        assert_eq!(capture_rx.try_recv().unwrap(), ("tab-2".to_string(), true));
        assert!(ctrl.should_capture("tab-2"));

        // Unsubscribe all 4 tabs: each emits its own browser_id halt event.
        for i in 1..=MAX_CAPTURED_BROWSERS {
            let tab = format!("tab-{i}");
            ctrl.unsubscribe(&tab, &format!("sub-{i}"));
            assert_eq!(capture_rx.try_recv().unwrap(), (tab.clone(), false));
            assert!(!ctrl.should_capture(&tab));
        }
    }
}
