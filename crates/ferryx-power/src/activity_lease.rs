//! Keeps the host out of system sleep while a remote client uses it.
//!
//! The gateway owns one [`ActivityLease`]. It holds a single [`SystemAwakeGuard`] while any of
//! these is live:
//! - a remote WebSocket attach ([`ActivityLease::attach`]), as long as the client sent input
//!   within [`IDLE_RELEASE`];
//! - a chat turn running for a remote device ([`ActivityLease::hold_during_turn`]);
//! - a remote device's user write over HTTP within the sliding [`HTTP_ACTIVITY_LEASE`] (reads,
//!   heartbeats and other client-timed requests do not count; see the gateway's
//!   `is_user_activity`).
//!
//! Only a paired device's bearer counts as remote. The desktop's own in-process chat is local use
//! and never takes the lease.
//!
//! The guard is released while the host runs on battery below [`BATTERY_FLOOR_PERCENT`] and
//! taken again once it charges or climbs back above it.
//!
//! Acquiring and dropping the guard can block on an OS round trip (D-Bus, IOKit) under the power
//! module's process-wide lock, and dropping it joins a thread on Linux, so neither ever happens on
//! a runtime thread or in a request path: one driver task owns the guard and moves every
//! acquire, drop and battery read onto a blocking thread. Callers only update counters. A failed
//! OS assertion is logged and published in [`LeaseStatus::inhibiting`] with its reason in
//! [`LeaseStatus::refused`] (the `awake` field of `GET /api/v1/capabilities`); it never fails a
//! remote request or socket.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use crate::sleep_inhibit::{on_battery_below, InhibitRefusal, SystemAwakeGuard};

/// How long one remote user write, a detach or a finished turn keeps the host awake.
pub const HTTP_ACTIVITY_LEASE: Duration = Duration::from_secs(5 * 60);
/// How long an open socket keeps the host awake after the client's last input or activity.
pub const IDLE_RELEASE: Duration = Duration::from_secs(30 * 60);
/// Below this charge, on battery, the host is allowed to sleep even with a client attached.
pub const BATTERY_FLOOR_PERCENT: u8 = 20;
/// How often the battery is read while a client wants the host awake.
const BATTERY_POLL: Duration = Duration::from_secs(60);
/// How often a running turn is asked whether it is still running.
const TURN_POLL: Duration = Duration::from_secs(30);
/// A turn that has not reported itself running yet is kept this long before it counts as done.
const TURN_START_GRACE: Duration = Duration::from_secs(60);
/// The reason the OS lists beside Ferryx's assertion.
const REASON: &str = "remote client active";

/// What the lease currently holds, as paired clients read it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseStatus {
    /// The lease holds a [`SystemAwakeGuard`].
    pub held: bool,
    /// The OS accepted the sleep assertion behind the guard.
    pub inhibiting: bool,
    /// Why the OS refused the assertion of a held lease; `None` while it is accepted or the
    /// lease is not held.
    pub refused: Option<InhibitRefusal>,
}

impl LeaseStatus {
    /// The status of a held lease whose OS assertion was accepted or refused.
    fn holding(refused: Option<InhibitRefusal>) -> Self {
        Self {
            held: true,
            inhibiting: refused.is_none(),
            refused,
        }
    }
}

/// The OS side of the lease. Both calls may block and run on a blocking thread only.
pub trait AwakePower: Send + Sync + 'static {
    /// Takes one awake guard and reports why no OS assertion backs it, `None` when one does.
    fn acquire(&self) -> (Box<dyn Send>, Option<InhibitRefusal>);
    /// True while the host runs on battery below [`BATTERY_FLOOR_PERCENT`].
    fn battery_low(&self) -> bool;
}

struct SystemPower;

impl AwakePower for SystemPower {
    fn acquire(&self) -> (Box<dyn Send>, Option<InhibitRefusal>) {
        let guard = SystemAwakeGuard::acquire(REASON);
        let refused = guard.refusal();
        (Box::new(guard), refused)
    }

    fn battery_low(&self) -> bool {
        on_battery_below(BATTERY_FLOOR_PERCENT)
    }
}

#[cfg(any(test, feature = "test-support"))]
struct NoPower;

#[cfg(any(test, feature = "test-support"))]
impl AwakePower for NoPower {
    fn acquire(&self) -> (Box<dyn Send>, Option<InhibitRefusal>) {
        (Box::new(()), None)
    }

    fn battery_low(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct Demand {
    sockets: usize,
    turns: usize,
    last_activity: Option<Instant>,
}

enum Want {
    Indefinite,
    Until(Instant),
    Nothing,
}

impl Demand {
    fn want(&self) -> Want {
        if self.turns > 0 {
            return Want::Indefinite;
        }
        match self.last_activity {
            Some(at) if self.sockets > 0 => Want::Until(at + IDLE_RELEASE),
            Some(at) => Want::Until(at + HTTP_ACTIVITY_LEASE),
            None => Want::Nothing,
        }
    }

    fn wanted_at(&self, now: Instant) -> bool {
        match self.want() {
            Want::Indefinite => true,
            Want::Until(until) => until > now,
            Want::Nothing => false,
        }
    }
}

struct Shared {
    demand: Mutex<Demand>,
    wake: Notify,
    closed: AtomicBool,
    driver_started: AtomicBool,
    power: Arc<dyn AwakePower>,
    status: watch::Sender<LeaseStatus>,
}

impl Shared {
    fn update(self: &Arc<Self>, change: impl FnOnce(&mut Demand)) {
        change(&mut self.demand.lock());
        self.wake_driver();
    }

    fn touch(self: &Arc<Self>) {
        let now = Instant::now();
        let was_wanted = {
            let mut demand = self.demand.lock();
            let was_wanted = demand.wanted_at(now);
            demand.last_activity = Some(now);
            was_wanted
        };
        // A live demand only moves its deadline later; the driver reads it when the old
        // deadline fires, so per-keystroke touches never wake it.
        if !was_wanted {
            self.wake_driver();
        }
    }

    fn wake_driver(self: &Arc<Self>) {
        if !self.driver_started.load(Ordering::Acquire) {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    if !self.driver_started.swap(true, Ordering::AcqRel) {
                        runtime.spawn(ferryx_foundation::task::boxed(drive(Arc::clone(self))));
                    }
                }
                Err(_) => {
                    tracing::debug!("remote activity outside a runtime; awake lease not driven");
                    return;
                }
            }
        }
        self.wake.notify_one();
    }
}

/// The gateway's awake lease. Dropping it releases the guard.
pub struct ActivityLease {
    shared: Arc<Shared>,
}

impl Default for ActivityLease {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityLease {
    pub fn new() -> Self {
        // Unit tests across the crate build gateways; none of them may take a real OS assertion.
        #[cfg(any(test, feature = "test-support"))]
        let power: Arc<dyn AwakePower> = Arc::new(NoPower);
        #[cfg(not(any(test, feature = "test-support")))]
        let power: Arc<dyn AwakePower> = Arc::new(SystemPower);
        Self::with_power(power)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_system_power() -> Self {
        Self::with_power(Arc::new(SystemPower))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn sockets(&self) -> usize {
        self.shared.demand.lock().sockets
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn last_activity(&self) -> Option<Instant> {
        self.shared.demand.lock().last_activity
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn wanted(&self) -> bool {
        self.shared.demand.lock().wanted_at(Instant::now())
    }

    pub fn with_power(power: Arc<dyn AwakePower>) -> Self {
        Self {
            shared: Arc::new(Shared {
                demand: Mutex::new(Demand::default()),
                wake: Notify::new(),
                closed: AtomicBool::new(false),
                driver_started: AtomicBool::new(false),
                power,
                status: watch::channel(LeaseStatus::default()).0,
            }),
        }
    }

    /// Records remote client input or a remote device's user write.
    pub fn touch(&self) {
        self.shared.touch();
    }

    /// Registers a remote WebSocket attach until the returned lease drops.
    pub fn attach(&self) -> SocketLease {
        let now = Instant::now();
        self.shared.update(|demand| {
            demand.sockets += 1;
            demand.last_activity = Some(now);
        });
        SocketLease {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Registers a running remote turn until the returned lease drops.
    pub fn turn(&self) -> TurnLease {
        self.shared.update(|demand| demand.turns += 1);
        TurnLease {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Keeps a turn lease while `running` answers true, asked every [`TURN_POLL`]. A turn that
    /// has not reported itself running yet gets [`TURN_START_GRACE`] first.
    pub fn hold_during_turn<F, Fut>(&self, mut running: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = bool> + Send + 'static,
    {
        let turn = self.turn();
        ferryx_foundation::task::spawn(async move {
            let started = Instant::now();
            let mut poll = tokio::time::interval_at(started + TURN_POLL, TURN_POLL);
            poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                poll.tick().await;
                if turn.shared.closed.load(Ordering::Acquire) {
                    break;
                }
                if !running().await && started.elapsed() >= TURN_START_GRACE {
                    break;
                }
            }
            drop(turn);
        });
    }

    /// Follows what the lease holds.
    pub fn subscribe(&self) -> watch::Receiver<LeaseStatus> {
        self.shared.status.subscribe()
    }

    /// What the lease holds now.
    pub fn status(&self) -> LeaseStatus {
        *self.shared.status.borrow()
    }
}

impl Drop for ActivityLease {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.wake.notify_one();
    }
}

/// One live remote socket. Dropping it starts the [`HTTP_ACTIVITY_LEASE`] tail.
#[must_use = "the socket stops counting as soon as the lease is dropped"]
pub struct SocketLease {
    shared: Arc<Shared>,
}

impl Drop for SocketLease {
    fn drop(&mut self) {
        let now = Instant::now();
        self.shared.update(|demand| {
            demand.sockets -= 1;
            demand.last_activity = Some(now);
        });
    }
}

/// One running remote turn. Dropping it starts the [`HTTP_ACTIVITY_LEASE`] tail.
#[must_use = "the turn stops counting as soon as the lease is dropped"]
pub struct TurnLease {
    shared: Arc<Shared>,
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        let now = Instant::now();
        self.shared.update(|demand| {
            demand.turns -= 1;
            demand.last_activity = Some(now);
        });
    }
}

/// Runs `operation` on a blocking thread; `None` when that thread panicked or was cancelled.
async fn blocking<T: Send + 'static>(
    what: &'static str,
    operation: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    match ferryx_foundation::blocking::run_blocking(move || Ok(operation())).await {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(what, %error, "awake lease blocking call failed");
            None
        }
    }
}

async fn release(shared: &Shared, held: &mut Option<Box<dyn Send>>) {
    if let Some(guard) = held.take() {
        blocking("release", move || drop(guard)).await;
        shared.status.send_replace(LeaseStatus::default());
        tracing::debug!("remote awake lease released");
    }
}

async fn drive(shared: Arc<Shared>) {
    let mut held: Option<Box<dyn Send>> = None;
    let mut battery_low = false;
    let mut battery_read_at: Option<Instant> = None;
    while !shared.closed.load(Ordering::Acquire) {
        let now = Instant::now();
        let (wanted, deadline) = {
            let demand = shared.demand.lock();
            let deadline = match demand.want() {
                Want::Until(until) if until > now => Some(until),
                _ => None,
            };
            (demand.wanted_at(now), deadline)
        };
        if wanted && battery_read_at.is_none_or(|at| now >= at + BATTERY_POLL) {
            let power = Arc::clone(&shared.power);
            let low = blocking("battery", move || power.battery_low())
                .await
                .unwrap_or(false);
            if low != battery_low {
                tracing::debug!(
                    low,
                    floor = BATTERY_FLOOR_PERCENT,
                    "remote awake lease battery state"
                );
            }
            battery_low = low;
            battery_read_at = Some(now);
        }
        let hold = wanted && !battery_low;
        if hold && held.is_none() {
            let power = Arc::clone(&shared.power);
            if let Some((guard, refused)) = blocking("acquire", move || power.acquire()).await {
                held = Some(guard);
                shared.status.send_replace(LeaseStatus::holding(refused));
                match refused {
                    None => tracing::debug!("remote awake lease acquired"),
                    Some(refused) => tracing::warn!(
                        ?refused,
                        "remote awake lease acquired, but the OS refused the sleep assertion"
                    ),
                }
            }
        } else if !hold {
            release(&shared, &mut held).await;
        }
        let battery_due = battery_read_at
            .filter(|_| wanted)
            .map(|at| at + BATTERY_POLL);
        let next = match (deadline, battery_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match next {
            Some(next) => {
                tokio::select! {
                    () = shared.wake.notified() => {}
                    () = tokio::time::sleep_until(next) => {}
                }
            }
            None => shared.wake.notified().await,
        }
    }
    release(&shared, &mut held).await;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct FakePower {
        acquired: AtomicUsize,
        released: Arc<AtomicUsize>,
        battery_low: AtomicBool,
        refused: Mutex<Option<InhibitRefusal>>,
    }

    struct FakeGuard(Arc<AtomicUsize>);

    impl Drop for FakeGuard {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl AwakePower for FakePower {
        fn acquire(&self) -> (Box<dyn Send>, Option<InhibitRefusal>) {
            self.acquired.fetch_add(1, Ordering::SeqCst);
            (
                Box::new(FakeGuard(Arc::clone(&self.released))),
                *self.refused.lock(),
            )
        }

        fn battery_low(&self) -> bool {
            self.battery_low.load(Ordering::SeqCst)
        }
    }

    fn lease() -> (ActivityLease, Arc<FakePower>, watch::Receiver<LeaseStatus>) {
        let power = Arc::new(FakePower::default());
        let lease = ActivityLease::with_power(Arc::clone(&power) as Arc<dyn AwakePower>);
        let status = lease.subscribe();
        (lease, power, status)
    }

    async fn until_held(status: &mut watch::Receiver<LeaseStatus>, held: bool, within: Duration) {
        tokio::time::timeout(within, status.wait_for(|status| status.held == held))
            .await
            .unwrap_or_else(|_| panic!("lease never became held={held} within {within:?}"))
            .expect("lease status channel open");
    }

    const SOON: Duration = Duration::from_secs(1);

    #[tokio::test(start_paused = true)]
    async fn attach_holds_and_detach_releases_after_the_http_lease() {
        let (lease, power, mut status) = lease();
        let socket = lease.attach();
        until_held(&mut status, true, SOON).await;
        assert!(status.borrow().inhibiting);
        assert_eq!(status.borrow().refused, None);

        let detached = Instant::now();
        drop(socket);
        until_held(&mut status, false, HTTP_ACTIVITY_LEASE + SOON).await;
        let held_for = detached.elapsed();
        assert!(
            held_for >= HTTP_ACTIVITY_LEASE && held_for < HTTP_ACTIVITY_LEASE + SOON,
            "released after {held_for:?}"
        );
        assert_eq!(power.acquired.load(Ordering::SeqCst), 1);
        assert_eq!(power.released.load(Ordering::SeqCst), 1);
    }

    /// A held lease the OS refused reports why, on the wire as the phone reads it, and the
    /// refusal is gone once the lease is released.
    #[tokio::test(start_paused = true)]
    async fn a_refused_assertion_is_reported_until_the_lease_is_released() {
        let (lease, power, mut status) = lease();
        *power.refused.lock() = Some(InhibitRefusal::AuthorizationRequired);
        let socket = lease.attach();
        until_held(&mut status, true, SOON).await;
        let held = lease.status();
        assert_eq!(
            held,
            LeaseStatus {
                held: true,
                inhibiting: false,
                refused: Some(InhibitRefusal::AuthorizationRequired),
            }
        );
        assert_eq!(
            serde_json::to_value(held).unwrap(),
            serde_json::json!({
                "held": true,
                "inhibiting": false,
                "refused": "authorizationRequired",
            })
        );
        drop(socket);
        until_held(&mut status, false, HTTP_ACTIVITY_LEASE + SOON).await;
        assert_eq!(lease.status(), LeaseStatus::default());
        assert_eq!(
            serde_json::to_value(lease.status()).unwrap()["refused"],
            serde_json::Value::Null
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_idle_socket_releases_after_thirty_minutes_and_input_extends_it() {
        let (lease, _power, mut status) = lease();
        let _socket = lease.attach();
        until_held(&mut status, true, SOON).await;

        tokio::time::sleep(Duration::from_secs(20 * 60)).await;
        assert!(status.borrow().held);
        let typed = Instant::now();
        lease.touch();

        until_held(&mut status, false, IDLE_RELEASE + SOON).await;
        let idle_for = typed.elapsed();
        assert!(
            idle_for >= IDLE_RELEASE && idle_for < IDLE_RELEASE + SOON,
            "released {idle_for:?} after the last input"
        );

        lease.touch();
        until_held(&mut status, true, SOON).await;
    }

    #[tokio::test(start_paused = true)]
    async fn low_battery_releases_and_charging_reacquires() {
        let (lease, power, mut status) = lease();
        let _socket = lease.attach();
        until_held(&mut status, true, SOON).await;

        power.battery_low.store(true, Ordering::SeqCst);
        until_held(&mut status, false, BATTERY_POLL + SOON).await;
        assert_eq!(power.released.load(Ordering::SeqCst), 1);

        power.battery_low.store(false, Ordering::SeqCst);
        lease.touch();
        until_held(&mut status, true, BATTERY_POLL + SOON).await;
        assert_eq!(power.acquired.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn low_battery_at_attach_never_acquires() {
        let (lease, power, mut status) = lease();
        power.battery_low.store(true, Ordering::SeqCst);
        let _socket = lease.attach();
        assert!(
            tokio::time::timeout(IDLE_RELEASE, status.wait_for(|status| status.held))
                .await
                .is_err()
        );
        assert_eq!(power.acquired.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_turn_holds_past_the_idle_limit_and_its_end_starts_the_tail() {
        let (lease, _power, mut status) = lease();
        let turn = lease.turn();
        until_held(&mut status, true, SOON).await;
        assert!(
            tokio::time::timeout(2 * IDLE_RELEASE, status.wait_for(|status| !status.held))
                .await
                .is_err(),
            "a running turn must keep the host awake"
        );

        let ended = Instant::now();
        drop(turn);
        until_held(&mut status, false, HTTP_ACTIVITY_LEASE + SOON).await;
        assert!(ended.elapsed() >= HTTP_ACTIVITY_LEASE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_watched_turn_ends_when_it_stops_reporting_running() {
        let (lease, _power, mut status) = lease();
        let running = Arc::new(AtomicBool::new(true));
        let probe = Arc::clone(&running);
        lease.hold_during_turn(move || {
            let running = probe.load(Ordering::SeqCst);
            async move { running }
        });
        until_held(&mut status, true, SOON).await;
        tokio::time::sleep(2 * IDLE_RELEASE).await;
        assert!(status.borrow().held);

        let stopped = Instant::now();
        running.store(false, Ordering::SeqCst);
        until_held(&mut status, false, TURN_POLL + HTTP_ACTIVITY_LEASE + SOON).await;
        let tail = stopped.elapsed();
        assert!(tail >= HTTP_ACTIVITY_LEASE && tail <= TURN_POLL + HTTP_ACTIVITY_LEASE);
    }

    #[tokio::test(start_paused = true)]
    async fn http_activity_slides_and_every_source_shares_one_guard() {
        let (lease, power, mut status) = lease();
        lease.touch();
        until_held(&mut status, true, SOON).await;
        tokio::time::sleep(Duration::from_secs(4 * 60)).await;
        let last = Instant::now();
        lease.touch();
        let socket = lease.attach();
        let turn = lease.turn();
        drop(socket);
        drop(turn);

        until_held(&mut status, false, HTTP_ACTIVITY_LEASE + SOON).await;
        assert!(last.elapsed() >= HTTP_ACTIVITY_LEASE);
        assert_eq!(power.acquired.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_lease_releases_the_guard() {
        let (lease, power, mut status) = lease();
        let _socket = lease.attach();
        until_held(&mut status, true, SOON).await;
        drop(lease);
        until_held(&mut status, false, SOON).await;
        assert_eq!(power.released.load(Ordering::SeqCst), 1);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[tokio::test(start_paused = true)]
    #[ignore = "takes a real OS sleep assertion; run on a host with --ignored --nocapture"]
    async fn live_lease_is_listed_by_the_os_while_a_client_is_attached() {
        use crate::sleep_inhibit::tests::os_listing;
        let listing = || async { tokio::task::spawn_blocking(os_listing).await.unwrap() };
        let listed = |listing: &str| listing.matches(REASON).count();
        let lease = ActivityLease::with_system_power();
        let mut status = lease.subscribe();

        let before = listing().await;
        println!("=== before attach ===\n{before}");
        let socket = lease.attach();
        until_held(&mut status, true, SOON).await;
        assert!(
            status.borrow().inhibiting,
            "the OS refused the sleep assertion"
        );
        let during = listing().await;
        println!("=== while attached ===\n{during}");
        assert_eq!(listed(&during), listed(&before) + 1);

        drop(socket);
        until_held(&mut status, false, HTTP_ACTIVITY_LEASE + SOON).await;
        let after = listing().await;
        println!("=== {HTTP_ACTIVITY_LEASE:?} after detach ===\n{after}");
        assert_eq!(listed(&after), listed(&before));
    }
}
