use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const LEASE_TTL: Duration = Duration::from_secs(15);
pub const MAX_CLAIMS_PER_SECOND: usize = 2;

/// Canonical concurrency budgets shared by the service broker and gateway admission controller.
pub const MAX_VIEWERS_PER_BROWSER: usize = 4;
pub const MAX_CONCURRENT_CAPTURED_BROWSERS: usize = 4;
/// Admission-layer alias for [`MAX_CONCURRENT_CAPTURED_BROWSERS`].
pub const MAX_CAPTURED_BROWSERS: usize = MAX_CONCURRENT_CAPTURED_BROWSERS;
pub const MAX_GLOBAL_DRIVERS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverLease {
    pub device_id: String,
    pub connection_id: String,
    pub subscription_id: String,
    pub browser_id: String,
    pub lease_epoch: u64,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteDriverError {
    Unauthorized(String),
    BrowserDriverBusy {
        current_owner: String,
        lease_epoch: u64,
    },
    StaleLease {
        expected: u64,
        actual: u64,
    },
    RateLimited,
    DesktopReclaimed,
    InvalidLease(&'static str),
}

impl std::fmt::Display for RemoteDriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(msg) => write!(f, "unauthorized driver claim: {}", msg),
            Self::BrowserDriverBusy {
                current_owner,
                lease_epoch,
            } => {
                write!(
                    f,
                    "driver lease busy: owned by {} at epoch {}",
                    current_owner, lease_epoch
                )
            }
            Self::StaleLease { expected, actual } => {
                write!(
                    f,
                    "stale driver lease: expected epoch {}, found {}",
                    expected, actual
                )
            }
            Self::RateLimited => write!(f, "driver claim rate limit exceeded"),
            Self::DesktopReclaimed => write!(f, "control has been reclaimed by desktop owner"),
            Self::InvalidLease(msg) => write!(f, "invalid driver lease: {}", msg),
        }
    }
}

impl std::error::Error for RemoteDriverError {}

#[derive(Default)]
struct EpochFence {
    /// Minimum next epoch accepted for a forced claim on each `browser_id`.
    tab_epoch_floor: HashMap<String, u64>,
    /// Minimum next epoch accepted for any `browser_id` after `desktop_reclaim_all`.
    reclaim_all_floor: u64,
    /// Tabs explicitly reclaimed by desktop owner (cleared on that tab's next fresh claim).
    reclaimed_tabs: HashSet<String>,
}

pub struct RemoteDriverBroker {
    current_lease: Arc<parking_lot::Mutex<HashMap<String, DriverLease>>>,
    epoch_counter: Arc<AtomicU64>,
    epoch_fence: Arc<parking_lot::Mutex<EpochFence>>,
    claim_history: Arc<parking_lot::Mutex<HashMap<String, Vec<Instant>>>>,
}

impl Default for RemoteDriverBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteDriverBroker {
    pub fn new() -> Self {
        Self {
            current_lease: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            epoch_counter: Arc::new(AtomicU64::new(1)),
            epoch_fence: Arc::new(parking_lot::Mutex::new(EpochFence::default())),
            claim_history: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }

    pub fn claim(
        &self,
        device_id: &str,
        connection_id: &str,
        subscription_id: &str,
        browser_id: &str,
        has_control: bool,
    ) -> Result<DriverLease, RemoteDriverError> {
        self.claim_with_epoch(
            device_id,
            connection_id,
            subscription_id,
            browser_id,
            has_control,
            0,
        )
    }

    pub fn claim_with_epoch(
        &self,
        device_id: &str,
        connection_id: &str,
        subscription_id: &str,
        browser_id: &str,
        has_control: bool,
        forced_epoch: u64,
    ) -> Result<DriverLease, RemoteDriverError> {
        if !has_control {
            return Err(RemoteDriverError::Unauthorized(
                "control permission required to claim driver lease".into(),
            ));
        }

        let now = Instant::now();

        // Rate limiting: max 2 claims/sec per device
        {
            let mut history = self.claim_history.lock();
            history.retain(|_, stamps| {
                stamps.retain(|&t| now.duration_since(t) < Duration::from_secs(1));
                !stamps.is_empty()
            });
            let timestamps = history.entry(device_id.to_string()).or_default();
            timestamps.retain(|&t| now.duration_since(t) < Duration::from_secs(1));
            if timestamps.len() >= MAX_CLAIMS_PER_SECOND {
                return Err(RemoteDriverError::RateLimited);
            }
            timestamps.push(now);
        }

        let mut guard = self.current_lease.lock();
        guard.retain(|_, lease| now < lease.expires_at);

        // Check if this tab already has an active lease.
        if let Some(current) = guard.get(browser_id) {
            // If same owner and same browser, refresh lease (idempotent same-owner renewal only, R6-8)
            if current.device_id == device_id
                && current.connection_id == connection_id
                && current.subscription_id == subscription_id
                && current.browser_id == browser_id
            {
                if forced_epoch > 0 && forced_epoch != current.lease_epoch {
                    return Err(RemoteDriverError::StaleLease {
                        expected: current.lease_epoch,
                        actual: forced_epoch,
                    });
                }
                let renewed = DriverLease {
                    device_id: device_id.to_string(),
                    connection_id: connection_id.to_string(),
                    subscription_id: subscription_id.to_string(),
                    browser_id: browser_id.to_string(),
                    lease_epoch: current.lease_epoch,
                    expires_at: now + LEASE_TTL,
                };
                guard.insert(browser_id.to_string(), renewed.clone());
                return Ok(renewed);
            }

            return Err(RemoteDriverError::BrowserDriverBusy {
                current_owner: current.device_id.clone(),
                lease_epoch: current.lease_epoch,
            });
        }

        // A single subscription is bound to one tab; reject rebinding it to another tab while active.
        if let Some(other) = guard
            .values()
            .find(|lease| lease.subscription_id == subscription_id)
        {
            return Err(RemoteDriverError::BrowserDriverBusy {
                current_owner: other.device_id.clone(),
                lease_epoch: other.lease_epoch,
            });
        }

        // Enforce machine-wide cap of active tab drivers.
        if guard.len() >= MAX_GLOBAL_DRIVERS {
            let (current_owner, lease_epoch) = guard
                .values()
                .min_by_key(|lease| lease.lease_epoch)
                .map(|lease| (lease.device_id.clone(), lease.lease_epoch))
                .unwrap_or_else(|| (String::new(), 0));
            return Err(RemoteDriverError::BrowserDriverBusy {
                current_owner,
                lease_epoch,
            });
        }

        // Previous lease on this tab expired or was None. Compare forced epoch only against this
        // tab's floor and the reclaim-all floor so out-of-order claims on other tabs still succeed.
        let mut fence = self.epoch_fence.lock();
        let tab_floor = fence.tab_epoch_floor.get(browser_id).copied().unwrap_or(1);
        let floor = tab_floor.max(fence.reclaim_all_floor).max(1);
        let new_epoch = if forced_epoch > 0 {
            if forced_epoch < floor {
                return Err(RemoteDriverError::StaleLease {
                    expected: floor,
                    actual: forced_epoch,
                });
            }
            self.epoch_counter
                .fetch_max(forced_epoch + 1, Ordering::SeqCst);
            forced_epoch
        } else {
            self.epoch_counter.fetch_max(floor, Ordering::SeqCst);
            self.epoch_counter.fetch_add(1, Ordering::SeqCst)
        };
        fence
            .tab_epoch_floor
            .insert(browser_id.to_string(), new_epoch + 1);
        fence.reclaimed_tabs.remove(browser_id);
        drop(fence);

        let lease = DriverLease {
            device_id: device_id.to_string(),
            connection_id: connection_id.to_string(),
            subscription_id: subscription_id.to_string(),
            browser_id: browser_id.to_string(),
            lease_epoch: new_epoch,
            expires_at: now + LEASE_TTL,
        };
        guard.insert(browser_id.to_string(), lease.clone());
        Ok(lease)
    }

    pub fn heartbeat(
        &self,
        device_id: &str,
        connection_id: &str,
        subscription_id: &str,
        lease_epoch: u64,
    ) -> Result<Duration, RemoteDriverError> {
        let now = Instant::now();
        let mut guard = self.current_lease.lock();

        let matched_browser = guard
            .iter()
            .find(|(_, lease)| lease.subscription_id == subscription_id)
            .map(|(browser_id, _)| browser_id.clone());

        if let Some(browser_id) = matched_browser {
            if now >= guard[&browser_id].expires_at {
                guard.remove(&browser_id);
                return Err(RemoteDriverError::StaleLease {
                    expected: lease_epoch,
                    actual: 0,
                });
            }

            let lease = guard
                .get_mut(&browser_id)
                .expect("browser_id matched while holding current_lease lock");
            if lease.lease_epoch != lease_epoch
                || lease.device_id != device_id
                || lease.connection_id != connection_id
            {
                return Err(RemoteDriverError::StaleLease {
                    expected: lease_epoch,
                    actual: lease.lease_epoch,
                });
            }

            // Authenticated owner heartbeat extends TTL
            lease.expires_at = now + LEASE_TTL;
            return Ok(LEASE_TTL);
        }

        let actual = guard
            .values()
            .find(|lease| now < lease.expires_at && lease.lease_epoch == lease_epoch)
            .map(|lease| lease.lease_epoch)
            .unwrap_or(0);
        Err(RemoteDriverError::StaleLease {
            expected: lease_epoch,
            actual,
        })
    }

    pub fn release(
        &self,
        subscription_id: &str,
        lease_epoch: u64,
    ) -> Result<bool, RemoteDriverError> {
        let now = Instant::now();
        let mut guard = self.current_lease.lock();

        let matched_browser = guard
            .iter()
            .find(|(_, lease)| lease.subscription_id == subscription_id)
            .map(|(browser_id, _)| browser_id.clone());

        if let Some(browser_id) = matched_browser {
            let lease = &guard[&browser_id];
            if lease.lease_epoch == lease_epoch {
                guard.remove(&browser_id);
                return Ok(true);
            }
            if now >= lease.expires_at {
                guard.remove(&browser_id);
                return Ok(false); // Idempotent release of already expired lease
            }
            return Err(RemoteDriverError::StaleLease {
                expected: lease_epoch,
                actual: lease.lease_epoch,
            });
        }

        if let Some(other) = guard
            .values()
            .find(|lease| now < lease.expires_at && lease.lease_epoch == lease_epoch)
        {
            return Err(RemoteDriverError::StaleLease {
                expected: lease_epoch,
                actual: other.lease_epoch,
            });
        }

        Ok(false) // Idempotent release
    }

    pub fn release_by_subscription(&self, subscription_id: &str) -> bool {
        let mut guard = self.current_lease.lock();
        let before = guard.len();
        guard.retain(|_, lease| lease.subscription_id != subscription_id);
        guard.len() < before
    }

    pub fn revoke_device(&self, device_id: &str) -> bool {
        let mut guard = self.current_lease.lock();
        let revoked_browsers: Vec<String> = guard
            .iter()
            .filter(|(_, lease)| lease.device_id == device_id)
            .map(|(browser_id, _)| browser_id.clone())
            .collect();
        if revoked_browsers.is_empty() {
            return false;
        }
        for browser_id in &revoked_browsers {
            guard.remove(browser_id);
        }
        let next_floor = self.epoch_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let mut fence = self.epoch_fence.lock();
        for browser_id in revoked_browsers {
            let entry = fence.tab_epoch_floor.entry(browser_id).or_insert(1);
            *entry = (*entry).max(next_floor);
        }
        true
    }

    /// Reclaims remote driver control for a single tab, raising only that tab's epoch floor.
    pub fn desktop_reclaim(&self, browser_id: &str) -> u64 {
        let mut guard = self.current_lease.lock();
        guard.remove(browser_id);
        let mut fence = self.epoch_fence.lock();
        fence.reclaimed_tabs.insert(browser_id.to_string());
        let reclaim_epoch = self.epoch_counter.fetch_add(1, Ordering::SeqCst);
        let next_floor = reclaim_epoch + 1;
        let entry = fence
            .tab_epoch_floor
            .entry(browser_id.to_string())
            .or_insert(1);
        *entry = (*entry).max(next_floor);
        reclaim_epoch
    }

    /// Reclaims remote driver control across every tab and raises the reclaim-all floor so no
    /// pre-reclaim forced epoch can be accepted on any tab (including previously unseen tabs).
    pub fn desktop_reclaim_all(&self) -> u64 {
        let mut guard = self.current_lease.lock();
        let mut fence = self.epoch_fence.lock();
        for browser_id in guard.drain().map(|(id, _)| id) {
            fence.reclaimed_tabs.insert(browser_id);
        }
        let reclaim_epoch = self.epoch_counter.fetch_add(1, Ordering::SeqCst);
        let next_floor = reclaim_epoch + 1;
        let reclaim_all_floor = fence.reclaim_all_floor.max(next_floor);
        fence.reclaim_all_floor = reclaim_all_floor;
        for floor in fence.tab_epoch_floor.values_mut() {
            *floor = (*floor).max(reclaim_all_floor);
        }
        reclaim_epoch
    }

    /// The next epoch this broker would hand out. Any other issuer minting epochs from a shared
    /// monotonic counter stays at or above this value.
    pub fn epoch_floor(&self) -> u64 {
        self.epoch_counter.load(Ordering::SeqCst)
    }

    /// Minimum forced epoch accepted for `browser_id` (the higher of that tab's floor and the
    /// global reclaim-all floor).
    pub fn epoch_floor_for(&self, browser_id: &str) -> u64 {
        let fence = self.epoch_fence.lock();
        fence
            .tab_epoch_floor
            .get(browser_id)
            .copied()
            .unwrap_or(1)
            .max(fence.reclaim_all_floor)
            .max(1)
    }

    pub fn validate_lease(
        &self,
        browser_id: &str,
        lease_epoch: u64,
        device_id: &str,
        connection_id: &str,
    ) -> Result<(), RemoteDriverError> {
        let now = Instant::now();
        let guard = self.current_lease.lock();

        if let Some(lease) = guard.get(browser_id) {
            if now >= lease.expires_at {
                return Err(RemoteDriverError::StaleLease {
                    expected: lease_epoch,
                    actual: 0,
                });
            }

            if lease.browser_id != browser_id
                || lease.lease_epoch != lease_epoch
                || lease.device_id != device_id
                || lease.connection_id != connection_id
            {
                return Err(RemoteDriverError::StaleLease {
                    expected: lease_epoch,
                    actual: lease.lease_epoch,
                });
            }

            return Ok(());
        }

        let fence = self.epoch_fence.lock();
        if fence.reclaimed_tabs.contains(browser_id)
            || (fence.reclaim_all_floor > 0 && lease_epoch < fence.reclaim_all_floor)
        {
            return Err(RemoteDriverError::DesktopReclaimed);
        }

        Err(RemoteDriverError::StaleLease {
            expected: lease_epoch,
            actual: 0,
        })
    }

    pub fn current_lease(&self, browser_id: &str) -> Option<DriverLease> {
        let now = Instant::now();
        let guard = self.current_lease.lock();
        guard
            .get(browser_id)
            .filter(|lease| now < lease.expires_at)
            .cloned()
    }

    pub fn active_leases(&self) -> Vec<DriverLease> {
        let now = Instant::now();
        let guard = self.current_lease.lock();
        guard
            .values()
            .filter(|lease| now < lease.expires_at)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_history_drops_devices_with_no_recent_claims() {
        let broker = RemoteDriverBroker::new();
        let stale = Instant::now()
            .checked_sub(Duration::from_secs(5))
            .expect("instant in the past");
        broker
            .claim_history
            .lock()
            .insert("dev-gone".to_string(), vec![stale]);
        broker.claim("dev-new", "conn", "sub", "b1", true).unwrap();
        let history = broker.claim_history.lock();
        assert!(
            !history.contains_key("dev-gone"),
            "devices whose claim window emptied must not keep a history key"
        );
        assert!(history.contains_key("dev-new"));
    }

    #[test]
    fn test_driver_lease_claim_and_expiry() {
        let broker = RemoteDriverBroker::new();

        // 1. Claim without control permission rejected
        let no_ctrl = broker.claim("dev1", "conn1", "sub1", "b1", false);
        assert!(matches!(no_ctrl, Err(RemoteDriverError::Unauthorized(_))));

        // 2. Claim with control succeeds with 15s TTL
        let lease = broker
            .claim("dev1", "conn1", "sub1", "b1", true)
            .expect("claim");
        assert_eq!(lease.device_id, "dev1");
        assert_eq!(lease.browser_id, "b1");
        assert_eq!(lease.lease_epoch, 1);
        assert!(lease.expires_at > Instant::now());

        // 3. Busy when another viewer claims the same tab before expiry
        let busy = broker.claim("dev2", "conn2", "sub2", "b1", true);
        assert!(matches!(
            busy,
            Err(RemoteDriverError::BrowserDriverBusy { .. })
        ));

        // 4. Targeting a different tab succeeds (leases are keyed per browserId)
        let lease_b2 = broker
            .claim("dev2", "conn2", "sub2", "b2", true)
            .expect("second tab claim succeeds");
        assert_eq!(lease_b2.device_id, "dev2");
        assert_eq!(lease_b2.browser_id, "b2");
        assert_eq!(lease_b2.lease_epoch, 2);

        // 5. Validation succeeds for each tab's valid lease
        assert!(broker
            .validate_lease("b1", lease.lease_epoch, "dev1", "conn1")
            .is_ok());
        assert!(broker
            .validate_lease("b2", lease_b2.lease_epoch, "dev2", "conn2")
            .is_ok());

        // 6. Validation fails for wrong browser or wrong device
        assert!(broker
            .validate_lease("b2", lease.lease_epoch, "dev1", "conn1")
            .is_err());
        assert!(broker
            .validate_lease("b1", lease.lease_epoch, "dev2", "conn1")
            .is_err());
    }

    #[test]
    fn test_driver_lease_heartbeat_renewal() {
        let broker = RemoteDriverBroker::new();
        let lease = broker.claim("dev1", "conn1", "sub1", "b1", true).unwrap();

        // Heartbeat by owner succeeds
        let remaining = broker
            .heartbeat("dev1", "conn1", "sub1", lease.lease_epoch)
            .unwrap();
        assert_eq!(remaining, LEASE_TTL);

        // Heartbeat by wrong subscriber fails
        let bad_sub = broker.heartbeat("dev1", "conn1", "sub2", lease.lease_epoch);
        assert!(matches!(bad_sub, Err(RemoteDriverError::StaleLease { .. })));

        // Heartbeat with wrong epoch fails
        let bad_epoch = broker.heartbeat("dev1", "conn1", "sub1", lease.lease_epoch + 99);
        assert!(matches!(
            bad_epoch,
            Err(RemoteDriverError::StaleLease { .. })
        ));
    }

    #[test]
    fn test_r6_8_claim_with_epoch_rejects_stale_and_decreasing_epochs() {
        let broker = RemoteDriverBroker::new();

        // 1. Initial claim at forced epoch 42 succeeds
        let lease = broker
            .claim_with_epoch("dev1", "conn1", "sub1", "b1", true, 42)
            .unwrap();
        assert_eq!(lease.lease_epoch, 42);

        // 2. Same-owner claim with decreasing epoch (1) must be rejected
        broker.claim_history.lock().clear();
        let stale_renewal = broker.claim_with_epoch("dev1", "conn1", "sub1", "b1", true, 1);
        assert!(
            matches!(
                stale_renewal,
                Err(RemoteDriverError::StaleLease {
                    expected: 42,
                    actual: 1
                })
            ),
            "Same-owner renewal with decreasing epoch must be rejected with StaleLease"
        );

        // 3. Same-owner claim with mismatched forced epoch (99) must be rejected (idempotent renewal only)
        broker.claim_history.lock().clear();
        let mismatch_renewal = broker.claim_with_epoch("dev1", "conn1", "sub1", "b1", true, 99);
        assert!(
            matches!(mismatch_renewal, Err(RemoteDriverError::StaleLease { .. })),
            "Same-owner renewal with mismatched epoch must be rejected"
        );

        // 4. Idempotent same-owner renewal with same epoch (42) or 0 succeeds
        broker.claim_history.lock().clear();
        let idemp_renewal = broker
            .claim_with_epoch("dev1", "conn1", "sub1", "b1", true, 42)
            .unwrap();
        assert_eq!(idemp_renewal.lease_epoch, 42);
        broker.claim_history.lock().clear();
        let idemp_zero = broker
            .claim_with_epoch("dev1", "conn1", "sub1", "b1", true, 0)
            .unwrap();
        assert_eq!(idemp_zero.lease_epoch, 42);

        // 5. Release lease
        assert!(broker.release("sub1", 42).unwrap());

        // 6. Fresh claim with stale epoch 10 (floor is 43) must be rejected
        broker.claim_history.lock().clear();
        let stale_fresh = broker.claim_with_epoch("dev2", "conn2", "sub2", "b1", true, 10);
        assert!(
            matches!(stale_fresh, Err(RemoteDriverError::StaleLease { .. })),
            "Fresh claim with epoch below monotonic floor must be rejected"
        );

        // 7. Fresh claim with monotonic epoch 50 succeeds (floor becomes 51)
        broker.claim_history.lock().clear();
        let fresh_ok = broker
            .claim_with_epoch("dev2", "conn2", "sub2", "b1", true, 50)
            .unwrap();
        assert_eq!(fresh_ok.lease_epoch, 50);

        // 8. Desktop reclaim advances monotonic floor for b1
        let reclaim_epoch = broker.desktop_reclaim("b1");
        assert!(reclaim_epoch >= 51);

        // 9. Replayed forced epoch 50 must be rejected
        broker.claim_history.lock().clear();
        let replay_after_reclaim = broker.claim_with_epoch("dev3", "conn3", "sub3", "b1", true, 50);
        assert!(
            matches!(
                replay_after_reclaim,
                Err(RemoteDriverError::StaleLease { .. })
            ),
            "Replayed forced epoch after reclaim must be rejected"
        );
    }

    #[test]
    fn test_driver_lease_release_and_race() {
        let broker = Arc::new(RemoteDriverBroker::new());
        let lease = broker.claim("dev1", "conn1", "sub1", "b1", true).unwrap();

        // Release by owner succeeds
        assert!(broker.release("sub1", lease.lease_epoch).unwrap());

        // Double release is idempotent
        assert!(!broker.release("sub1", lease.lease_epoch).unwrap());

        // Concurrent racing claims from multiple threads guarantee exactly one winner
        let mut handles = Vec::new();
        for i in 0..10 {
            let b = Arc::clone(&broker);
            handles.push(std::thread::spawn(move || {
                let dev = format!("dev_{}", i);
                let conn = format!("conn_{}", i);
                let sub = format!("sub_{}", i);
                b.claim(&dev, &conn, &sub, "b1", true)
            }));
        }

        let mut successes = 0;
        let mut busy_count = 0;
        for h in handles {
            let res = h.join().unwrap();
            match res {
                Ok(_) => successes += 1,
                Err(RemoteDriverError::BrowserDriverBusy { .. }) => busy_count += 1,
                Err(e) => panic!("unexpected error: {:?}", e),
            }
        }

        assert_eq!(successes, 1, "exactly one winner in race");
        assert_eq!(
            busy_count, 9,
            "all other racing claims are rejected as busy"
        );
    }

    #[test]
    fn test_driver_lease_desktop_reclaim() {
        let broker = RemoteDriverBroker::new();
        let lease_b1 = broker.claim("dev1", "conn1", "sub1", "b1", true).unwrap();
        let lease_b2 = broker.claim("dev2", "conn2", "sub2", "b2", true).unwrap();

        // Per-tab desktop reclaim clears only b1 and increments epoch
        let new_epoch = broker.desktop_reclaim("b1");
        assert!(new_epoch > lease_b1.lease_epoch);

        // Validation with old b1 lease epoch fails with DesktopReclaimed
        let err = broker.validate_lease("b1", lease_b1.lease_epoch, "dev1", "conn1");
        assert!(matches!(err, Err(RemoteDriverError::DesktopReclaimed)));
        assert_eq!(broker.current_lease("b1"), None);

        // b2 remains active and valid
        assert!(broker
            .validate_lease("b2", lease_b2.lease_epoch, "dev2", "conn2")
            .is_ok());
        assert_eq!(broker.current_lease("b2"), Some(lease_b2.clone()));

        // Reclaim-all clears remaining tabs
        let reclaim_all_epoch = broker.desktop_reclaim_all();
        assert!(reclaim_all_epoch > new_epoch);
        assert!(matches!(
            broker.validate_lease("b2", lease_b2.lease_epoch, "dev2", "conn2"),
            Err(RemoteDriverError::DesktopReclaimed)
        ));
        assert_eq!(broker.current_lease("b2"), None);
    }

    #[test]
    fn test_driver_lease_no_auto_takeover() {
        let broker = RemoteDriverBroker::new();
        let _lease = broker.claim("dev1", "conn1", "sub1", "b1", true).unwrap();

        // Unsubscribe releases lease
        assert!(broker.release_by_subscription("sub1"));

        // NO auto-takeover: current lease is None, no fallback to another viewer
        assert_eq!(broker.current_lease("b1"), None);

        // Another viewer must explicitly claim
        let claim2 = broker.claim("dev2", "conn2", "sub2", "b1", true);
        assert!(claim2.is_ok());
    }

    #[test]
    fn test_renewal_rejects_mismatched_connection_or_browser() {
        let broker = RemoteDriverBroker::new();
        let initial = broker
            .claim_with_epoch("dev1", "conn1", "sub1", "b1", true, 7)
            .expect("initial claim");

        broker.claim_history.lock().clear();
        let diff_conn = broker.claim_with_epoch("dev1", "conn2", "sub1", "b1", true, 7);
        assert!(matches!(
            diff_conn,
            Err(RemoteDriverError::BrowserDriverBusy { .. })
        ));

        broker.claim_history.lock().clear();
        let diff_browser = broker.claim_with_epoch("dev1", "conn1", "sub1", "b2", true, 7);
        assert!(matches!(
            diff_browser,
            Err(RemoteDriverError::BrowserDriverBusy { .. })
        ));

        let current = broker.current_lease("b1").expect("lease remains active");
        assert_eq!(current.connection_id, initial.connection_id);
        assert_eq!(current.browser_id, initial.browser_id);
        assert_eq!(current.lease_epoch, initial.lease_epoch);
    }

    #[test]
    fn test_canonical_budget_constants() {
        assert_eq!(MAX_GLOBAL_DRIVERS, 8);
        assert_eq!(MAX_CONCURRENT_CAPTURED_BROWSERS, 4);
        assert_eq!(MAX_CAPTURED_BROWSERS, 4);
        assert_eq!(MAX_VIEWERS_PER_BROWSER, 4);
        assert_eq!(LEASE_TTL, Duration::from_secs(15));
        assert_eq!(MAX_CLAIMS_PER_SECOND, 2);
    }

    #[test]
    fn test_out_of_order_cross_tab_forced_epochs_succeed_and_stale_same_tab_fails() {
        let broker = RemoteDriverBroker::new();

        // Tab A claim with forced epoch 3 arrives first.
        let lease_a = broker
            .claim_with_epoch("dev-a", "conn-a", "sub-a", "tab-a", true, 3)
            .expect("tab A claim at epoch 3");
        assert_eq!(lease_a.lease_epoch, 3);
        assert_eq!(broker.epoch_floor(), 4);
        assert_eq!(broker.epoch_floor_for("tab-a"), 4);
        assert_eq!(broker.epoch_floor_for("tab-b"), 1);

        // Tab B claim with older forced epoch 2 arrives later out of order -> must still succeed!
        let lease_b = broker
            .claim_with_epoch("dev-b", "conn-b", "sub-b", "tab-b", true, 2)
            .expect("tab B out-of-order claim at epoch 2 must succeed");
        assert_eq!(lease_b.lease_epoch, 2);
        assert_eq!(broker.epoch_floor(), 4);
        assert_eq!(broker.epoch_floor_for("tab-b"), 3);

        // Both leases are simultaneously valid and heartbeat independently.
        assert!(broker.validate_lease("tab-a", 3, "dev-a", "conn-a").is_ok());
        assert!(broker.validate_lease("tab-b", 2, "dev-b", "conn-b").is_ok());
        assert_eq!(
            broker.heartbeat("dev-a", "conn-a", "sub-a", 3).unwrap(),
            LEASE_TTL
        );
        assert_eq!(
            broker.heartbeat("dev-b", "conn-b", "sub-b", 2).unwrap(),
            LEASE_TTL
        );

        // Releasing tab B and replaying epoch 2 on tab B is refused as stale.
        assert!(broker.release("sub-b", 2).unwrap());
        let stale_b = broker.claim_with_epoch("dev-c", "conn-c", "sub-c", "tab-b", true, 2);
        assert!(matches!(
            stale_b,
            Err(RemoteDriverError::StaleLease {
                expected: 3,
                actual: 2
            })
        ));

        // Tab B still accepts epoch 3 (above tab B's floor of 3) even though global counter is 4.
        let fresh_b = broker
            .claim_with_epoch("dev-c", "conn-c", "sub-c", "tab-b", true, 3)
            .expect("tab B accepts epoch equal to its own floor");
        assert_eq!(fresh_b.lease_epoch, 3);
    }

    #[test]
    fn test_desktop_reclaim_tab_vs_reclaim_all_epoch_fences() {
        let broker = RemoteDriverBroker::new();
        let lease_a = broker
            .claim_with_epoch("dev-a", "conn-a", "sub-a", "tab-a", true, 5)
            .unwrap();
        let lease_b = broker
            .claim_with_epoch("dev-b", "conn-b", "sub-b", "tab-b", true, 4)
            .unwrap();

        // Reclaim only tab-a: raises tab-a's floor without disturbing tab-b or unseen tab-c.
        let tab_reclaim = broker.desktop_reclaim("tab-a");
        assert!(tab_reclaim >= 6);
        assert!(matches!(
            broker.validate_lease("tab-a", lease_a.lease_epoch, "dev-a", "conn-a"),
            Err(RemoteDriverError::DesktopReclaimed)
        ));
        assert!(broker
            .validate_lease("tab-b", lease_b.lease_epoch, "dev-b", "conn-b")
            .is_ok());
        // Stale epoch on tab-a is refused.
        assert!(matches!(
            broker.claim_with_epoch("dev-x", "conn-x", "sub-x", "tab-a", true, tab_reclaim),
            Err(RemoteDriverError::StaleLease { .. })
        ));
        // An in-flight older forced epoch on unseen tab-c is NOT blocked by per-tab reclaim of tab-a.
        let lease_c = broker
            .claim_with_epoch("dev-c", "conn-c", "sub-c", "tab-c", true, 3)
            .expect("per-tab reclaim on tab-a must not fence tab-c");
        assert_eq!(lease_c.lease_epoch, 3);

        // Reclaim-all raises every tab's floor, including previously unseen tab-d.
        let all_reclaim = broker.desktop_reclaim_all();
        assert!(all_reclaim > tab_reclaim);
        let floor_after_all = all_reclaim + 1;

        for tab in ["tab-a", "tab-b", "tab-c", "tab-d"] {
            assert!(
                broker.epoch_floor_for(tab) >= floor_after_all,
                "reclaim-all must raise floor for {tab}"
            );
            let stale = broker.claim_with_epoch(
                &format!("dev-stale-{tab}"),
                &format!("conn-stale-{tab}"),
                &format!("sub-stale-{tab}"),
                tab,
                true,
                all_reclaim,
            );
            assert!(
                matches!(stale, Err(RemoteDriverError::StaleLease { .. })),
                "stale epoch after reclaim-all must be refused for {tab}"
            );
        }

        // Fresh claim at or above floor_after_all succeeds.
        let fresh = broker
            .claim_with_epoch(
                "dev-ok",
                "conn-ok",
                "sub-ok",
                "tab-d",
                true,
                floor_after_all,
            )
            .expect("claim clearing reclaim-all floor succeeds");
        assert_eq!(fresh.lease_epoch, floor_after_all);
    }

    #[test]
    fn test_max_global_drivers_limit_allows_eight_and_refuses_ninth() {
        let broker = RemoteDriverBroker::new();
        let mut leases = Vec::new();
        for i in 0..MAX_GLOBAL_DRIVERS {
            let lease = broker
                .claim(
                    &format!("dev-{i}"),
                    &format!("conn-{i}"),
                    &format!("sub-{i}"),
                    &format!("tab-{i}"),
                    true,
                )
                .expect("claims within MAX_GLOBAL_DRIVERS succeed");
            leases.push(lease);
        }
        assert_eq!(broker.active_leases().len(), MAX_GLOBAL_DRIVERS);

        // 9th concurrent tab driver is refused as busy.
        let ninth = broker.claim("dev-8", "conn-8", "sub-8", "tab-8", true);
        assert!(matches!(
            ninth,
            Err(RemoteDriverError::BrowserDriverBusy { .. })
        ));

        // Releasing one frees a slot so the 9th succeeds.
        assert!(broker.release("sub-0", leases[0].lease_epoch).unwrap());
        let ninth_ok = broker
            .claim("dev-8", "conn-8", "sub-8", "tab-8", true)
            .expect("9th tab driver succeeds after one releases");
        assert_eq!(ninth_ok.browser_id, "tab-8");
        assert_eq!(broker.active_leases().len(), MAX_GLOBAL_DRIVERS);
    }
}
