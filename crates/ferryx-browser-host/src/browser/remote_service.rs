use super::remote_bridge_protocol::MAX_FRAME_PAYLOAD_BYTES;
use super::remote_driver::{RemoteDriverBroker, RemoteDriverError};
use crate::browser::manager::BrowserManager;
use crate::browser::model::*;
use crate::browser::security::BrowserError;
use crate::browser::snapshot_source::{
    BrowserSnapshotSource, SnapshotFormat, SnapshotOptions, UnsupportedSnapshotSource,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

// Canonical concurrency budgets re-exported from `remote_driver`.
pub use super::remote_driver::{
    MAX_CAPTURED_BROWSERS, MAX_CONCURRENT_CAPTURED_BROWSERS, MAX_GLOBAL_DRIVERS,
    MAX_VIEWERS_PER_BROWSER,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteServiceError {
    QuotaExceeded(&'static str),
    StaleLease,
    StaleInstance,
    StaleGeneration,
    StaleSnapshot,
    SnapshotMapMismatch,
    BrowserNotFound(String),
    Internal(String),
    DesktopReclaimed,
}

impl std::fmt::Display for RemoteServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::QuotaExceeded(msg) => write!(f, "quota exceeded: {}", msg),
            Self::StaleLease => write!(f, "stale driver lease"),
            Self::StaleInstance => write!(f, "stale browser instance"),
            Self::StaleGeneration => write!(f, "stale document generation"),
            Self::StaleSnapshot => write!(f, "stale snapshot reference"),
            Self::SnapshotMapMismatch => write!(f, "snapshot target map revision mismatch"),
            Self::BrowserNotFound(id) => write!(f, "browser session not found: {}", id),
            Self::Internal(msg) => write!(f, "internal error: {}", msg),
            Self::DesktopReclaimed => write!(f, "control reclaimed by desktop owner"),
        }
    }
}

impl std::error::Error for RemoteServiceError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedCaptureProfile {
    pub format: SnapshotFormat,
    pub quality: u8,
    pub interval_ms: u64,
    pub max_edge: u32,
}

impl Default for NegotiatedCaptureProfile {
    fn default() -> Self {
        Self {
            format: SnapshotFormat::Jpeg { quality: 70 },
            quality: 70,
            interval_ms: 80,
            max_edge: 2048,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ViewerInfo {
    pub subscription_id: String,
    pub device_id: String,
    pub viewer_instance_id: String,
    pub stream_id: u32,
    pub unacked_seq: Option<u32>,
    pub pending_frame: Option<(u32, Vec<u8>)>,
    pub joined_at: Instant,
    pub paused: bool,
    pub stalled: bool,
}

type FrameBroadcasters =
    Arc<parking_lot::Mutex<HashMap<String, tokio::sync::broadcast::Sender<Vec<u8>>>>>;
type LastFrames = Arc<parking_lot::Mutex<HashMap<String, Vec<u8>>>>;

type SubscribersPerBrowser = Arc<parking_lot::Mutex<HashMap<String, HashMap<String, ViewerInfo>>>>;
type QuarantinedPermits = Arc<
    parking_lot::Mutex<
        HashMap<String, crate::browser::snapshot_source::SnapshotCallbackCoordinator>,
    >,
>;

/// The shared maps a capture producer releases when it stops for good.
#[derive(Clone)]
struct ProducerStopper {
    subscribers: SubscribersPerBrowser,
    producer_active: Arc<parking_lot::Mutex<HashMap<String, bool>>>,
    producer_handles: Arc<parking_lot::Mutex<HashMap<String, tokio::task::AbortHandle>>>,
    active_stream_ids: Arc<parking_lot::Mutex<HashMap<String, u32>>>,
    captures_in_progress: Arc<AtomicUsize>,
    quarantined_permits: QuarantinedPermits,
    last_frames: LastFrames,
}

impl ProducerStopper {
    /// Frees the producer's capture slot. Each map is locked on its own and released before
    /// the next one is taken. subscribe and unsubscribe hold subscribers and then
    /// producer_active, so holding producer_active here while waiting for subscribers
    /// deadlocks against them.
    fn stop(&self, browser_id: &str, drop_subscribers: bool) {
        let mut active_map = self.producer_active.lock();
        if let Some(active) = active_map.get_mut(browser_id) {
            if *active {
                *active = false;
                self.captures_in_progress.fetch_sub(1, Ordering::SeqCst);
            }
        }
        drop(active_map);
        self.active_stream_ids.lock().remove(browser_id);
        self.producer_handles.lock().remove(browser_id);
        self.last_frames.lock().remove(browser_id);
        if drop_subscribers {
            self.subscribers.lock().remove(browser_id);
        }
    }

    /// Completes a quarantined timed-out capture so its native-capture permit returns.
    fn release_quarantine(&self, browser_id: &str) {
        let coord_opt = self.quarantined_permits.lock().remove(browser_id);
        if let Some(coord) = coord_opt {
            let _ = coord.complete(Err(crate::browser::security::BrowserError::Internal(
                "webview closed or quarantine reclaimed".into(),
            )
            .into()));
        }
    }
}

#[derive(Clone)]
pub struct BrowserRemoteService {
    manager: BrowserManager,
    driver_broker: Arc<RemoteDriverBroker>,
    subscribers_per_browser: SubscribersPerBrowser,
    producer_active: Arc<parking_lot::Mutex<HashMap<String, bool>>>,
    producer_handles: Arc<parking_lot::Mutex<HashMap<String, tokio::task::AbortHandle>>>,
    active_stream_ids: Arc<parking_lot::Mutex<HashMap<String, u32>>>,
    negotiated_profiles: Arc<parking_lot::Mutex<HashMap<String, NegotiatedCaptureProfile>>>,
    captures_in_progress: Arc<AtomicUsize>,
    stream_counter: Arc<AtomicU64>,
    desktop_epoch: Arc<AtomicU64>,
    service_epoch: u64,
    frame_broadcaster: FrameBroadcasters,
    last_frames: LastFrames,
    snapshot_source: Arc<parking_lot::RwLock<Arc<dyn BrowserSnapshotSource>>>,
    native_capture_semaphore: Arc<tokio::sync::Semaphore>,
    quarantined_permits: QuarantinedPermits,
    visibility_notify: Arc<tokio::sync::Notify>,
}

pub static ACTIVE_REMOTE_SERVICE: parking_lot::RwLock<Option<Arc<BrowserRemoteService>>> =
    parking_lot::RwLock::new(None);

pub fn get_active_service() -> Option<Arc<BrowserRemoteService>> {
    ACTIVE_REMOTE_SERVICE.read().clone()
}

pub struct CommandGuardParams<'a> {
    pub browser_id: &'a str,
    pub lease_epoch: u64,
    pub device_id: &'a str,
    pub connection_id: &'a str,
    pub instance_id: &'a str,
    pub desktop_epoch: u64,
    pub generation: u64,
}

impl BrowserRemoteService {
    pub fn new(manager: BrowserManager, driver_broker: Arc<RemoteDriverBroker>) -> Self {
        let svc = Self {
            manager,
            driver_broker,
            subscribers_per_browser: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            producer_active: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            producer_handles: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            active_stream_ids: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            negotiated_profiles: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            captures_in_progress: Arc::new(AtomicUsize::new(0)),
            stream_counter: Arc::new(AtomicU64::new(1)),
            desktop_epoch: Arc::new(AtomicU64::new(1)),
            service_epoch: 1,
            frame_broadcaster: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            last_frames: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            snapshot_source: Arc::new(parking_lot::RwLock::new(Arc::new(
                UnsupportedSnapshotSource,
            ))),
            native_capture_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            quarantined_permits: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            visibility_notify: Arc::new(tokio::sync::Notify::new()),
        };
        *ACTIVE_REMOTE_SERVICE.write() = Some(Arc::new(svc.clone()));
        svc
    }

    pub fn with_snapshot_source(
        manager: BrowserManager,
        driver_broker: Arc<RemoteDriverBroker>,
        snapshot_source: Arc<dyn BrowserSnapshotSource>,
    ) -> Self {
        let svc = Self {
            manager,
            driver_broker,
            subscribers_per_browser: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            producer_active: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            producer_handles: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            active_stream_ids: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            negotiated_profiles: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            captures_in_progress: Arc::new(AtomicUsize::new(0)),
            stream_counter: Arc::new(AtomicU64::new(1)),
            desktop_epoch: Arc::new(AtomicU64::new(1)),
            service_epoch: 1,
            frame_broadcaster: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            last_frames: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            snapshot_source: Arc::new(parking_lot::RwLock::new(snapshot_source)),
            native_capture_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            quarantined_permits: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            visibility_notify: Arc::new(tokio::sync::Notify::new()),
        };
        *ACTIVE_REMOTE_SERVICE.write() = Some(Arc::new(svc.clone()));
        svc
    }

    pub fn set_snapshot_source(&self, snapshot_source: Arc<dyn BrowserSnapshotSource>) {
        *self.snapshot_source.write() = snapshot_source;
    }

    pub fn frame_broadcaster(&self) -> &FrameBroadcasters {
        &self.frame_broadcaster
    }

    pub fn latest_frame(&self, browser_id: &str) -> Option<Vec<u8>> {
        self.last_frames.lock().get(browser_id).cloned()
    }

    pub fn active_stream_id(&self, browser_id: &str) -> Option<u32> {
        let active_streams = self.active_stream_ids.lock();
        active_streams.get(browser_id).copied()
    }

    pub fn native_capture_semaphore(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.native_capture_semaphore
    }

    pub fn is_native_capture_active(&self) -> bool {
        self.native_capture_semaphore.available_permits() == 0
    }

    pub fn release_quarantine(&self, browser_id: &str) {
        self.producer_stopper().release_quarantine(browser_id);
    }

    fn producer_stopper(&self) -> ProducerStopper {
        ProducerStopper {
            subscribers: Arc::clone(&self.subscribers_per_browser),
            producer_active: Arc::clone(&self.producer_active),
            producer_handles: Arc::clone(&self.producer_handles),
            active_stream_ids: Arc::clone(&self.active_stream_ids),
            captures_in_progress: Arc::clone(&self.captures_in_progress),
            quarantined_permits: Arc::clone(&self.quarantined_permits),
            last_frames: Arc::clone(&self.last_frames),
        }
    }

    pub fn subscribe_frames(&self, browser_id: &str) -> tokio::sync::broadcast::Receiver<Vec<u8>> {
        let mut broadcasters = self.frame_broadcaster.lock();
        let tx = broadcasters
            .entry(browser_id.to_string())
            .or_insert_with(|| tokio::sync::broadcast::channel(4).0);
        tx.subscribe()
    }

    pub fn driver_broker(&self) -> &Arc<RemoteDriverBroker> {
        &self.driver_broker
    }

    pub fn service_epoch(&self) -> u64 {
        self.service_epoch
    }

    pub fn desktop_epoch(&self) -> u64 {
        self.desktop_epoch.load(Ordering::SeqCst)
    }

    pub fn increment_desktop_epoch(&self) -> u64 {
        self.desktop_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn is_snapshot_supported(&self) -> bool {
        self.snapshot_source.read().is_supported()
    }

    pub fn snapshot_source(&self) -> Arc<dyn BrowserSnapshotSource> {
        self.snapshot_source.read().clone()
    }

    /// Wakes parked capture producers immediately when a browser becomes visible again.
    pub fn notify_visibility_changed(&self) {
        self.visibility_notify.notify_waiters();
    }

    pub fn set_viewer_paused(&self, browser_id: &str, subscription_id: &str, paused: bool) {
        let mut subs = self.subscribers_per_browser.lock();
        if let Some(browser_subs) = subs.get_mut(browser_id) {
            if let Some(viewer) = browser_subs.get_mut(subscription_id) {
                viewer.paused = paused;
            }
        }
        drop(subs);
        if !paused {
            self.visibility_notify.notify_waiters();
        }
    }

    pub fn set_viewer_stalled(&self, browser_id: &str, subscription_id: &str, stalled: bool) {
        let mut subs = self.subscribers_per_browser.lock();
        if let Some(browser_subs) = subs.get_mut(browser_id) {
            if let Some(viewer) = browser_subs.get_mut(subscription_id) {
                viewer.stalled = stalled;
            }
        }
        drop(subs);
        if !stalled {
            self.visibility_notify.notify_waiters();
        }
    }

    pub fn get_viewer_info(&self, browser_id: &str, subscription_id: &str) -> Option<ViewerInfo> {
        let subs = self.subscribers_per_browser.lock();
        subs.get(browser_id)
            .and_then(|m| m.get(subscription_id))
            .cloned()
    }

    pub fn is_viewer_paused(&self, browser_id: &str, subscription_id: &str) -> bool {
        let subs = self.subscribers_per_browser.lock();
        subs.get(browser_id)
            .and_then(|m| m.get(subscription_id))
            .is_some_and(|v| v.paused)
    }

    pub fn is_viewer_stalled(&self, browser_id: &str, subscription_id: &str) -> bool {
        let subs = self.subscribers_per_browser.lock();
        subs.get(browser_id)
            .and_then(|m| m.get(subscription_id))
            .is_some_and(|v| v.stalled)
    }

    /// Subscribes a viewer to a browser's shared screencast producer.
    /// Enforces budget: max 4 viewers per browser, max 4 concurrently-captured browsers.
    pub fn subscribe(
        &self,
        browser_id: &str,
        device_id: &str,
        viewer_instance_id: &str,
    ) -> Result<String, RemoteServiceError> {
        self.subscribe_with_profile(browser_id, device_id, viewer_instance_id, None)
            .map(|(sub_id, _)| sub_id)
    }

    pub fn subscribe_with_profile(
        &self,
        browser_id: &str,
        device_id: &str,
        viewer_instance_id: &str,
        requested_profile: Option<NegotiatedCaptureProfile>,
    ) -> Result<(String, NegotiatedCaptureProfile), RemoteServiceError> {
        // A hidden session is admitted, not refused: its producer parks while it is hidden and
        // its state reports `paused` with reason `hidden`, so the viewer resumes on its own
        // when the desktop shows the page again.
        self.manager
            .is_visible(browser_id)
            .map_err(|e| RemoteServiceError::BrowserNotFound(e.to_string()))?;

        let mut subs_map = self.subscribers_per_browser.lock();
        let mut active_map = self.producer_active.lock();

        let browser_subs = subs_map.entry(browser_id.to_string()).or_default();
        let was_empty = browser_subs.is_empty();

        // Check viewer limit per browser (max 4)
        if browser_subs.len() >= MAX_VIEWERS_PER_BROWSER {
            return Err(RemoteServiceError::QuotaExceeded(
                "max 4 viewers per browser reached",
            ));
        }

        // Check concurrent captured browser limit (max 4)
        let is_currently_captured = active_map.get(browser_id).copied().unwrap_or(false);
        if !is_currently_captured {
            let active_browser_count = active_map.values().filter(|&&active| active).count();
            if active_browser_count >= MAX_CONCURRENT_CAPTURED_BROWSERS {
                return Err(RemoteServiceError::QuotaExceeded(
                    "max 4 concurrently captured browsers reached",
                ));
            }
            // Activate producer for this browser
            active_map.insert(browser_id.to_string(), true);
            self.captures_in_progress.fetch_add(1, Ordering::SeqCst);
        }

        let subscription_id = format!("sub_{}", Uuid::new_v4());
        let stream_id = {
            let mut active_streams = self.active_stream_ids.lock();
            *active_streams
                .entry(browser_id.to_string())
                .or_insert_with(|| self.stream_counter.fetch_add(1, Ordering::SeqCst) as u32)
        };

        let negotiated = if was_empty {
            let prof = requested_profile.unwrap_or_default();
            self.negotiated_profiles
                .lock()
                .insert(browser_id.to_string(), prof.clone());
            prof
        } else {
            self.negotiated_profiles
                .lock()
                .get(browser_id)
                .cloned()
                .unwrap_or_default()
        };

        browser_subs.insert(
            subscription_id.clone(),
            ViewerInfo {
                subscription_id: subscription_id.clone(),
                device_id: device_id.to_string(),
                viewer_instance_id: viewer_instance_id.to_string(),
                stream_id,
                unacked_seq: None,
                pending_frame: None,
                joined_at: Instant::now(),
                paused: false,
                stalled: false,
            },
        );

        drop(active_map);
        drop(subs_map);

        if was_empty {
            self.spawn_capture_producer(browser_id.to_string(), stream_id, negotiated.clone());
        } else {
            // Deliver the latest cached frame immediately to newly joined viewers even when
            // the page is static, and wake the producer if it was parked.
            if let Some(cached_frame) = self.last_frames.lock().get(browser_id).cloned() {
                if let Some(tx) = self.frame_broadcaster.lock().get(browser_id).cloned() {
                    let _ = tx.send(cached_frame);
                }
            }
            self.visibility_notify.notify_waiters();
        }

        Ok((subscription_id, negotiated))
    }

    /// Unsubscribes a viewer.
    /// If subscriber count reaches 0, producer is stopped immediately (0 subscribers -> 0 captures).
    pub fn unsubscribe(&self, browser_id: &str, subscription_id: &str) -> bool {
        let mut subs_map = self.subscribers_per_browser.lock();
        let mut active_map = self.producer_active.lock();

        let mut removed = false;
        if let Some(browser_subs) = subs_map.get_mut(browser_id) {
            if browser_subs.remove(subscription_id).is_some() {
                removed = true;
                // Also release any driver lease owned by this subscription
                self.driver_broker.release_by_subscription(subscription_id);
            }

            // If 0 subscribers remain, stop producer immediately
            if browser_subs.is_empty() {
                if let Some(active) = active_map.get_mut(browser_id) {
                    if *active {
                        *active = false;
                        self.captures_in_progress.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                self.active_stream_ids.lock().remove(browser_id);
                self.negotiated_profiles.lock().remove(browser_id);
                if let Some(handle) = self.producer_handles.lock().remove(browser_id) {
                    handle.abort();
                }
                self.frame_broadcaster.lock().remove(browser_id);
                self.last_frames.lock().remove(browser_id);
            }
        }

        let stopped = subs_map.get(browser_id).is_some_and(|subs| subs.is_empty());
        drop(active_map);
        drop(subs_map);
        // The last viewer left a closed browser: no producer remains to capture it, so a
        // capture quarantined on its webview, whose callback may never arrive, is released.
        if stopped && self.manager.get_state(browser_id).is_err() {
            self.release_quarantine(browser_id);
        }

        removed
    }

    pub fn is_producer_active(&self, browser_id: &str) -> bool {
        let active_map = self.producer_active.lock();
        active_map.get(browser_id).copied().unwrap_or(false)
    }

    pub fn active_capture_count(&self) -> usize {
        self.captures_in_progress.load(Ordering::SeqCst)
    }

    pub fn subscriber_count(&self, browser_id: &str) -> usize {
        let subs_map = self.subscribers_per_browser.lock();
        subs_map.get(browser_id).map(|s| s.len()).unwrap_or(0)
    }

    fn spawn_capture_producer(
        &self,
        browser_id: String,
        stream_id: u32,
        profile: NegotiatedCaptureProfile,
    ) {
        if let Some(existing) = self.producer_handles.lock().remove(&browser_id) {
            existing.abort();
        }

        let handle = match tokio::runtime::Handle::try_current() {
            Ok(h) => h,
            Err(_) => return, // No Tokio runtime active (e.g. synchronous unit test), skip spawning capture loop
        };

        let tx = {
            let mut broadcasters = self.frame_broadcaster.lock();
            broadcasters
                .entry(browser_id.clone())
                .or_insert_with(|| tokio::sync::broadcast::channel(4).0)
                .clone()
        };

        let subscribers_map = Arc::clone(&self.subscribers_per_browser);
        let stopper = self.producer_stopper();
        let snapshot_source_holder = Arc::clone(&self.snapshot_source);
        let native_capture_semaphore = Arc::clone(&self.native_capture_semaphore);
        let quarantined_permits = Arc::clone(&self.quarantined_permits);
        let visibility_notify = Arc::clone(&self.visibility_notify);
        let last_frames = Arc::clone(&self.last_frames);
        let manager = self.manager.clone();
        let desktop_epoch = Arc::clone(&self.desktop_epoch);
        let service_epoch = self.service_epoch;
        let browser_id_clone = browser_id.clone();

        let join_handle = handle.spawn(ferryx_foundation::task::boxed(async move {
            const INVISIBLE_BACKOFF_INTERVAL: std::time::Duration =
                std::time::Duration::from_millis(500);
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(
                profile.interval_ms.clamp(50, 5000),
            ));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut seq: u32 = 0;
            let mut had_receivers = false;

            loop {
                interval.tick().await;

                let rx_count = tx.receiver_count();
                if rx_count > 0 {
                    had_receivers = true;
                } else if had_receivers {
                    // All frame receivers disconnected: stop GUI capture immediately (R6-9)
                    stopper.stop(&browser_id_clone, true);
                    break;
                }

                // Register wakeup interest before sampling eligibility/visibility so a concurrent
                // notify_visibility_changed() or viewer unpause cannot be missed.
                let wake = visibility_notify.notified();
                tokio::pin!(wake);
                wake.as_mut().enable();

                // While active subscribers > 0
                let (has_active_subscribers, has_eligible_subscribers) = {
                    let subs = subscribers_map.lock();
                    if let Some(s) = subs.get(&browser_id_clone) {
                        let active = !s.is_empty();
                        let eligible = s.values().any(|v| !v.paused && !v.stalled);
                        (active, eligible)
                    } else {
                        (false, false)
                    }
                };

                if !has_active_subscribers {
                    stopper.stop(&browser_id_clone, false);
                    break;
                }

                if !has_eligible_subscribers {
                    // Capture only for eligible consumers/credit: park while all viewers are paused or stalled
                    tokio::select! {
                        _ = wake => interval.reset_immediately(),
                        _ = tokio::time::sleep(INVISIBLE_BACKOFF_INTERVAL) => interval.reset_immediately(),
                    }
                    continue;
                }

                let visible = match manager.is_visible(&browser_id_clone) {
                    Ok(v) => v,
                    Err(_) => {
                        stopper.stop(&browser_id_clone, false);
                        stopper.release_quarantine(&browser_id_clone);
                        break;
                    }
                };

                if !visible {
                    // Back off while invisible instead of polling get_state() at capture cadence;
                    // wake immediately on notify_visibility_changed() or re-check at slow cadence.
                    tokio::select! {
                        _ = wake => interval.reset_immediately(),
                        _ = tokio::time::sleep(INVISIBLE_BACKOFF_INTERVAL) => interval.reset_immediately(),
                    }
                    continue;
                }

                let state = match manager.get_state(&browser_id_clone) {
                    Ok(s) => s,
                    Err(_) => {
                        // The session is gone: free the capture slot, and release a capture
                        // quarantined on its webview, whose callback may never arrive. No
                        // capture of this producer is in flight here. The viewers stay, so
                        // their unsubscribe still releases any driver lease they hold.
                        stopper.stop(&browser_id_clone, false);
                        stopper.release_quarantine(&browser_id_clone);
                        break;
                    }
                };

                if !state.visible {
                    continue;
                }

                let (bounds, zoom, viewport_rev) = manager
                    .get_geometry(&browser_id_clone)
                    .unwrap_or((None, 1.0, 1));
                let capture_rect = bounds.unwrap_or(LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    width: 1024.0,
                    height: 768.0,
                });

                let (raw_w, raw_h) = if capture_rect.width > 0.0 && capture_rect.height > 0.0 {
                    (
                        (capture_rect.width * zoom.max(1.0)).round() as u32,
                        (capture_rect.height * zoom.max(1.0)).round() as u32,
                    )
                } else {
                    (1024, 768)
                };
                let (clamped_w, clamped_h) =
                    crate::browser::snapshot_source::clamp_capture_dimensions(
                        raw_w.min(profile.max_edge),
                        raw_h.min(profile.max_edge),
                    );
                let snapshot_options = match profile.format {
                    SnapshotFormat::Png => SnapshotOptions::png().with_bounds(clamped_w, clamped_h),
                    SnapshotFormat::Jpeg { quality } => {
                        SnapshotOptions::jpeg(quality).with_bounds(clamped_w, clamped_h)
                    }
                };

                // Sample immutable ticket before acquisition (R5-9):
                // (instance_id, service_epoch, desktop_epoch, generation, viewport_revision)
                let ticket_instance_id = match manager.get_instance_id(&browser_id_clone) {
                    Ok(id) => id,
                    Err(_) => {
                        // Session gone before this tick's capture started.
                        stopper.stop(&browser_id_clone, false);
                        stopper.release_quarantine(&browser_id_clone);
                        break;
                    }
                };
                let ticket_service_epoch = service_epoch;
                let ticket_desktop_epoch = desktop_epoch.load(Ordering::SeqCst);
                let ticket_generation = state.generation;
                let ticket_viewport_rev = viewport_rev;

                // Acquire shared native-capture permit
                let permit = match native_capture_semaphore.clone().try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => {
                        // Shared native-capture permit is already held by an in-flight capture or quarantined timeout.
                        // Skip tick so overlapping captures cannot run across producer restarts or iterations.
                        continue;
                    }
                };

                let (coordinator, _rx) =
                    crate::browser::snapshot_source::SnapshotCallbackCoordinator::new();
                let permit_slot = Arc::new(parking_lot::Mutex::new(Some(permit)));
                let ps = permit_slot.clone();
                let qp = Arc::clone(&quarantined_permits);
                let b_id = browser_id_clone.clone();
                coordinator.set_permit_releaser(move || {
                    let mut guard = ps.lock();
                    if let Some(p) = guard.take() {
                        drop(p);
                    }
                    qp.lock().remove(&b_id);
                });

                let webview_source = snapshot_source_holder.read().clone();
                #[cfg(all(
                    feature = "desktop",
                    any(target_os = "windows", target_os = "macos", target_os = "linux")
                ))]
                let engine_source = crate::browser::agent::cef_backend::EngineSnapshotSource {
                    browser_id: &browser_id_clone,
                };
                #[cfg(all(
                    feature = "desktop",
                    any(target_os = "windows", target_os = "macos", target_os = "linux")
                ))]
                // A Chromium tab paints outside the webview its label names.
                let source: &dyn crate::browser::snapshot_source::BrowserSnapshotSource =
                    if crate::browser::cef_engine::is_cef_tab(&browser_id_clone) {
                        &engine_source
                    } else {
                        &*webview_source
                    };
                #[cfg(not(all(
                    feature = "desktop",
                    any(target_os = "windows", target_os = "macos", target_os = "linux")
                )))]
                let source = &*webview_source;
                let snapshot_res = source
                    .take_snapshot_coordinated(
                        &state.webview_label,
                        snapshot_options,
                        coordinator.clone(),
                    )
                    .await;

                // A timeout is the coordinator's typed flag (or the typed wait-timeout code),
                // never the error text.
                let is_timeout = match &snapshot_res {
                    Err(e) => {
                        coordinator.is_timed_out()
                            || e.code == ferryx_foundation::ipc_error::IpcErrorCode::BrowserWaitTimeout
                    }
                    _ => false,
                };
                if is_timeout {
                    // Retain coordinator and permit in quarantined_permits until callback completion!
                    quarantined_permits
                        .lock()
                        .insert(browser_id_clone.clone(), coordinator);
                } else {
                    let mut guard = permit_slot.lock();
                    if let Some(p) = guard.take() {
                        drop(p);
                    }
                }

                let snapshot = match snapshot_res {
                    Ok(s) => s,
                    Err(_) => continue,
                };

                // Revalidate current state immediately before publication (R4-7 Part C, R5-9):
                // Ticket was sampled before the await; require exact match on (instance_id, service_epoch, desktop_epoch, generation, viewport_revision)
                let current_state = match manager.get_state(&browser_id_clone) {
                    Ok(s) => s,
                    Err(_) => {
                        // Session gone after this tick's capture completed.
                        stopper.stop(&browser_id_clone, false);
                        stopper.release_quarantine(&browser_id_clone);
                        break;
                    }
                };

                if !current_state.visible {
                    // Visibility loss halts publication
                    continue;
                }

                let current_instance_id = manager
                    .get_instance_id(&browser_id_clone)
                    .unwrap_or_default();
                let current_desktop_epoch = desktop_epoch.load(Ordering::SeqCst);
                let (_, _, current_viewport_rev) = manager
                    .get_geometry(&browser_id_clone)
                    .unwrap_or((None, 1.0, 1));

                if current_instance_id != ticket_instance_id
                    || current_state.generation != ticket_generation
                    || current_desktop_epoch != ticket_desktop_epoch
                    || current_viewport_rev != ticket_viewport_rev
                {
                    // Ticket mismatch! Drop frame sampled before instance/epoch/generation/viewport change;
                    // advance seq to emit a resync sequence gap
                    seq = seq.wrapping_add(1);
                    continue;
                }

                seq = seq.wrapping_add(1);

                let format_byte = match snapshot.format {
                    SnapshotFormat::Jpeg { .. } => super::remote_bridge_protocol::FRAME_FORMAT_JPEG,
                    SnapshotFormat::Png => super::remote_bridge_protocol::FRAME_FORMAT_PNG,
                };

                let metadata = ferryx_browser::remote::browser_protocol::BrowserFrameMetadata {
                    offset_top: 0.0,
                    page_scale_factor: zoom,
                    device_width: capture_rect.width,
                    device_height: capture_rect.height,
                    image_width: snapshot.width,
                    image_height: snapshot.height,
                    scroll_offset_x: 0.0,
                    scroll_offset_y: 0.0,
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0),
                    stream_id,
                    browser_instance_id: ticket_instance_id,
                    browser_service_epoch: ticket_service_epoch.to_string(),
                    desktop_epoch: ticket_desktop_epoch.to_string(),
                    document_generation: ticket_generation.to_string(),
                    viewport_revision: ticket_viewport_rev.to_string(),
                    capture_rect: ferryx_browser::remote::browser_protocol::BrowserCaptureRect {
                        x: capture_rect.x,
                        y: capture_rect.y,
                        width: capture_rect.width,
                        height: capture_rect.height,
                    },
                    geometry_source: "wkSnapshot".to_string(),
                };

                let frame_bytes = match super::remote_bridge_protocol::encode_frame(
                    format_byte,
                    seq,
                    &metadata,
                    &snapshot.bytes,
                ) {
                    Ok(frame_bytes) => frame_bytes,
                    Err(error) => {
                        tracing::warn!(
                            browser_id = %browser_id_clone,
                            seq,
                            image_width = snapshot.width,
                            image_height = snapshot.height,
                            image_bytes = snapshot.bytes.len(),
                            %error,
                            "dropped a remote browser frame that failed to encode"
                        );
                        continue;
                    }
                };
                last_frames
                    .lock()
                    .insert(browser_id_clone.clone(), frame_bytes.clone());
                if tx.send(frame_bytes).is_err() && had_receivers {
                    // All frame receivers disconnected during send: stop GUI capture immediately (R6-9)
                    stopper.stop(&browser_id_clone, true);
                    break;
                }
            }
        }));

        self.producer_handles
            .lock()
            .insert(browser_id, join_handle.abort_handle());
    }

    /// Latest-only frame admission logic.
    /// Returns which subscribers should receive this frame immediately.
    pub fn admit_frame(
        &self,
        browser_id: &str,
        seq: u32,
        frame_bytes: Vec<u8>,
    ) -> Result<Vec<String>, RemoteServiceError> {
        // Permanent drop if oversized
        if frame_bytes.len() > MAX_FRAME_PAYLOAD_BYTES {
            return Ok(Vec::new()); // dropped permanently, no infinite retries
        }

        let mut subs_map = self.subscribers_per_browser.lock();
        let browser_subs = match subs_map.get_mut(browser_id) {
            Some(s) => s,
            None => return Ok(Vec::new()),
        };

        let mut immediate_subscribers = Vec::new();
        for (sub_id, viewer) in browser_subs.iter_mut() {
            if viewer.unacked_seq.is_none() {
                // Viewer is ready for immediate frame
                viewer.unacked_seq = Some(seq);
                immediate_subscribers.push(sub_id.clone());
            } else {
                // Viewer is busy with an in-flight unacknowledged frame.
                // Replace pending_frame with the latest frame only (drop older pending frames).
                viewer.pending_frame = Some((seq, frame_bytes.clone()));
            }
        }

        Ok(immediate_subscribers)
    }

    /// Handles a frame ACK from a viewer.
    /// If a newer pending frame exists, returns it for immediate dispatch.
    pub fn acknowledge_frame(
        &self,
        browser_id: &str,
        subscription_id: &str,
        seq: u32,
    ) -> Option<Vec<u8>> {
        let mut subs_map = self.subscribers_per_browser.lock();
        let browser_subs = subs_map.get_mut(browser_id)?;
        let viewer = browser_subs.get_mut(subscription_id)?;

        if viewer.unacked_seq == Some(seq) {
            viewer.unacked_seq = None;
            // Pop the pending latest frame if one was queued
            if let Some((pending_seq, pending)) = viewer.pending_frame.take() {
                viewer.unacked_seq = Some(pending_seq);
                return Some(pending);
            }
        }

        None
    }

    /// Records a new DOM automation snapshot, issuing a fresh snapshot_id and incrementing map_revision.
    pub fn record_snapshot(
        &self,
        browser_id: &str,
        generation: u64,
        targets: Vec<BrowserAutomationTarget>,
    ) -> Result<(String, u64), RemoteServiceError> {
        self.manager
            .record_remote_snapshot(browser_id, generation, targets)
            .map_err(|e| match e {
                BrowserError::AutomationSnapshotStale => RemoteServiceError::StaleGeneration,
                BrowserError::NotFound(id) => RemoteServiceError::BrowserNotFound(id),
                other => RemoteServiceError::Internal(other.to_string()),
            })
    }

    /// Verifies reference-based click/fill target using separate snapshot_id and immutable map_revision.
    pub fn verify_snapshot_ref(
        &self,
        browser_id: &str,
        snapshot_id: &str,
        map_revision: u64,
        reference: &str,
    ) -> Result<String, RemoteServiceError> {
        self.manager
            .verify_remote_target(browser_id, snapshot_id, map_revision, reference)
            .map_err(|e| match e {
                BrowserError::AutomationSnapshotStale => RemoteServiceError::SnapshotMapMismatch,
                BrowserError::AutomationTargetNotFound(_) => RemoteServiceError::StaleSnapshot,
                BrowserError::NotFound(id) => RemoteServiceError::BrowserNotFound(id),
                other => RemoteServiceError::Internal(other.to_string()),
            })
    }

    /// Validates all guards before executing a mutation command:
    /// lease validity, browser instance ID, desktop epoch, and document generation.
    pub fn execute_command_guard(
        &self,
        params: CommandGuardParams<'_>,
    ) -> Result<(), RemoteServiceError> {
        let CommandGuardParams {
            browser_id,
            lease_epoch,
            device_id,
            connection_id,
            instance_id,
            desktop_epoch,
            generation,
        } = params;
        // 1. Lease guard
        self.driver_broker
            .validate_lease(browser_id, lease_epoch, device_id, connection_id)
            .map_err(|e| match e {
                RemoteDriverError::DesktopReclaimed => RemoteServiceError::DesktopReclaimed,
                _ => RemoteServiceError::StaleLease,
            })?;

        // 2. Desktop epoch guard
        if desktop_epoch != self.desktop_epoch() {
            return Err(RemoteServiceError::StaleLease);
        }

        // 3. Instance ID guard
        let actual_instance = self
            .manager
            .get_instance_id(browser_id)
            .map_err(|e| RemoteServiceError::BrowserNotFound(e.to_string()))?;
        if actual_instance != instance_id {
            return Err(RemoteServiceError::StaleInstance);
        }

        // 4. Document generation guard
        let state = self
            .manager
            .get_state(browser_id)
            .map_err(|e| RemoteServiceError::BrowserNotFound(e.to_string()))?;
        if state.generation != generation {
            return Err(RemoteServiceError::StaleGeneration);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_service() -> (BrowserRemoteService, String) {
        let manager = BrowserManager::new();
        let state = manager
            .register_session(CreateBrowserRequest {
                browser_id: Some("test-b1".into()),
                workspace_id: Some("ws-1".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: Some(LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 600.0,
                }),
                visible: Some(true),
            })
            .unwrap();

        let broker = Arc::new(RemoteDriverBroker::new());
        let service = BrowserRemoteService::new(manager, broker);
        (service, state.browser_id)
    }

    #[test]
    fn hidden_browser_subscription_is_admitted_as_paused_not_refused() {
        // Given a browser the desktop is not showing, when a phone subscribes, then the viewer
        // is admitted (its producer parks while hidden) instead of failing the whole stream; an
        // unknown browser is still refused.
        let (service, b1) = create_test_service();
        service.manager.set_visible(&b1, false).unwrap();

        let sub = service
            .subscribe(&b1, "dev1", "v1")
            .expect("a hidden browser is admitted");
        assert_eq!(service.subscriber_count(&b1), 1);
        assert!(service.unsubscribe(&b1, &sub));

        assert!(matches!(
            service.subscribe("missing", "dev1", "v1"),
            Err(RemoteServiceError::BrowserNotFound(_))
        ));
    }

    #[test]
    fn test_stale_rejections_and_identity() {
        let (service, b1) = create_test_service();
        let sub = service.subscribe(&b1, "dev1", "v1").unwrap();

        // Claim driver lease
        let lease = service
            .driver_broker()
            .claim("dev1", "conn1", &sub, &b1, true)
            .unwrap();

        let instance_id = service.manager.get_instance_id(&b1).unwrap();
        let desktop_epoch = service.desktop_epoch();
        let generation = service.manager.get_state(&b1).unwrap().generation;

        // 1. Valid command guard passes
        assert!(service
            .execute_command_guard(crate::browser::remote_service::CommandGuardParams {
                browser_id: &b1,
                lease_epoch: lease.lease_epoch,
                device_id: "dev1",
                connection_id: "conn1",
                instance_id: &instance_id,
                desktop_epoch,
                generation
            })
            .is_ok());

        // 2. Stale lease epoch rejected
        assert!(matches!(
            service.execute_command_guard(crate::browser::remote_service::CommandGuardParams {
                browser_id: &b1,
                lease_epoch: lease.lease_epoch + 1,
                device_id: "dev1",
                connection_id: "conn1",
                instance_id: &instance_id,
                desktop_epoch,
                generation
            }),
            Err(RemoteServiceError::StaleLease)
        ));

        // 3. Stale instance ID rejected
        assert!(matches!(
            service.execute_command_guard(crate::browser::remote_service::CommandGuardParams {
                browser_id: &b1,
                lease_epoch: lease.lease_epoch,
                device_id: "dev1",
                connection_id: "conn1",
                instance_id: "wrong-instance-id",
                desktop_epoch,
                generation
            }),
            Err(RemoteServiceError::StaleInstance)
        ));

        // 4. Stale desktop epoch rejected
        assert!(matches!(
            service.execute_command_guard(crate::browser::remote_service::CommandGuardParams {
                browser_id: &b1,
                lease_epoch: lease.lease_epoch,
                device_id: "dev1",
                connection_id: "conn1",
                instance_id: &instance_id,
                desktop_epoch: desktop_epoch + 1,
                generation
            }),
            Err(RemoteServiceError::StaleLease)
        ));

        // 5. Stale document generation rejected
        assert!(matches!(
            service.execute_command_guard(crate::browser::remote_service::CommandGuardParams {
                browser_id: &b1,
                lease_epoch: lease.lease_epoch,
                device_id: "dev1",
                connection_id: "conn1",
                instance_id: &instance_id,
                desktop_epoch,
                generation: generation + 1
            }),
            Err(RemoteServiceError::StaleGeneration)
        ));
    }

    #[test]
    fn test_snapshot_map_revision_check() {
        let (service, b1) = create_test_service();
        let state = service.manager.get_state(&b1).unwrap();

        let targets1 = vec![BrowserAutomationTarget {
            reference: "btn-submit".into(),
            selector: "#submit".into(),
        }];

        let (snap1_id, rev1) = service
            .record_snapshot(&b1, state.generation, targets1)
            .unwrap();

        // Valid reference resolution
        let sel = service
            .verify_snapshot_ref(&b1, &snap1_id, rev1, "btn-submit")
            .unwrap();
        assert_eq!(sel, "#submit");

        // Stale snapshot reference or wrong map revision rejected
        assert!(matches!(
            service.verify_snapshot_ref(&b1, "old-snap-id", rev1, "btn-submit"),
            Err(RemoteServiceError::SnapshotMapMismatch)
        ));

        assert!(matches!(
            service.verify_snapshot_ref(&b1, &snap1_id, rev1 + 1, "btn-submit"),
            Err(RemoteServiceError::SnapshotMapMismatch)
        ));

        // New snapshot in same document generation replaces target map and increments revision
        let targets2 = vec![BrowserAutomationTarget {
            reference: "btn-next".into(),
            selector: "#next".into(),
        }];
        let (snap2_id, rev2) = service
            .record_snapshot(&b1, state.generation, targets2)
            .unwrap();
        assert_ne!(snap1_id, snap2_id);
        assert_eq!(rev2, rev1 + 1);

        // Old snap1_id is now rejected
        assert!(matches!(
            service.verify_snapshot_ref(&b1, &snap1_id, rev1, "btn-submit"),
            Err(RemoteServiceError::SnapshotMapMismatch)
        ));

        // New snap2_id is accepted
        let sel2 = service
            .verify_snapshot_ref(&b1, &snap2_id, rev2, "btn-next")
            .unwrap();
        assert_eq!(sel2, "#next");
    }

    #[test]
    fn test_latest_only_frame_admission() {
        let (service, b1) = create_test_service();
        let sub1 = service.subscribe(&b1, "dev1", "v1").unwrap();

        // 1. Frame 1 admitted immediately
        let frame1 = vec![1, 2, 3];
        let immediate1 = service.admit_frame(&b1, 1, frame1).unwrap();
        assert_eq!(immediate1, vec![sub1.clone()]);

        // 2. While frame 1 is unacknowledged, frame 2 arrives -> queued in pending_frame (latest)
        let frame2 = vec![4, 5, 6];
        let immediate2 = service.admit_frame(&b1, 2, frame2.clone()).unwrap();
        assert!(
            immediate2.is_empty(),
            "busy viewer does not get immediate delivery"
        );

        // 3. Frame 3 arrives before ACK -> replaces frame 2 in pending_frame (frame 2 dropped!)
        let frame3 = vec![7, 8, 9];
        let immediate3 = service.admit_frame(&b1, 3, frame3.clone()).unwrap();
        assert!(immediate3.is_empty());

        // 4. Viewer ACKs frame 1 -> gets frame 3 (latest only, frame 2 was dropped)
        let next_frame = service.acknowledge_frame(&b1, &sub1, 1);
        assert_eq!(next_frame, Some(frame3));

        let frame4 = vec![10, 11, 12];
        assert!(service
            .admit_frame(&b1, 4, frame4.clone())
            .unwrap()
            .is_empty());
        assert_eq!(service.acknowledge_frame(&b1, &sub1, 1), None);
        assert_eq!(service.acknowledge_frame(&b1, &sub1, 3), Some(frame4));

        // 5. Oversized frame (> 2MiB) is permanently dropped
        let huge_frame = vec![0u8; MAX_FRAME_PAYLOAD_BYTES + 1];
        let admitted_huge = service.admit_frame(&b1, 4, huge_frame).unwrap();
        assert!(admitted_huge.is_empty());
    }

    #[test]
    fn last_unsubscribe_closes_frame_channel_and_resubscribe_gets_a_new_channel() {
        let (service, browser_id) = create_test_service();
        let first = service.subscribe(&browser_id, "dev1", "v1").unwrap();
        let second = service.subscribe(&browser_id, "dev2", "v2").unwrap();
        let mut frames = service.subscribe_frames(&browser_id);
        assert!(service.unsubscribe(&browser_id, &first));
        assert!(matches!(
            frames.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(service.unsubscribe(&browser_id, &second));
        assert!(matches!(
            frames.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Closed)
        ));
        let third = service.subscribe(&browser_id, "dev1", "v3").unwrap();
        let mut replacement = service.subscribe_frames(&browser_id);
        service
            .frame_broadcaster
            .lock()
            .get(&browser_id)
            .unwrap()
            .send(vec![7])
            .unwrap();
        assert_eq!(replacement.try_recv().unwrap(), vec![7]);
        assert!(service.unsubscribe(&browser_id, &third));
    }

    #[tokio::test]
    async fn test_r5_9_producer_ticket_drops_frame_on_instance_replacement() {
        struct SingleCoordinatedSource {
            started_tx: tokio::sync::mpsc::Sender<()>,
            proceed_rx: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<()>>,
        }

        impl crate::browser::snapshot_source::BrowserSnapshotSource for SingleCoordinatedSource {
            fn is_supported(&self) -> bool {
                true
            }
            fn capture_snapshot<'a>(
                &'a self,
                webview_label: &'a str,
                options: crate::browser::snapshot_source::SnapshotOptions,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                crate::browser::snapshot_source::BrowserSnapshot,
                                ferryx_foundation::ipc_error::IpcError,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                let (coordinator, _) =
                    crate::browser::snapshot_source::SnapshotCallbackCoordinator::new();
                self.take_snapshot_coordinated(webview_label, options, coordinator)
            }
            fn take_snapshot_coordinated<'a>(
                &'a self,
                _webview_label: &'a str,
                _options: crate::browser::snapshot_source::SnapshotOptions,
                _coordinator: crate::browser::snapshot_source::SnapshotCallbackCoordinator,
            ) -> crate::BoxFuture<
                'a,
                Result<
                    crate::browser::snapshot_source::BrowserSnapshot,
                    ferryx_foundation::ipc_error::IpcError,
                >,
            > {
                Box::pin(async move {
                    let _ = self.started_tx.send(()).await;
                    let _ = self.proceed_rx.lock().await.recv().await;
                    Ok(crate::browser::snapshot_source::BrowserSnapshot::new(
                        crate::browser::snapshot_source::sample_valid_jpeg_bytes(),
                        crate::browser::snapshot_source::SnapshotFormat::Jpeg { quality: 80 },
                        800,
                        600,
                    ))
                })
            }
        }

        let (service, b1) = create_test_service();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::channel(1);
        let (proceed_tx, proceed_rx) = tokio::sync::mpsc::channel(1);

        let source = Arc::new(SingleCoordinatedSource {
            started_tx,
            proceed_rx: tokio::sync::Mutex::new(proceed_rx),
        });
        service.set_snapshot_source(source);

        let mut frame_rx = service.subscribe_frames(&b1);
        let old_instance_id = service.manager.get_instance_id(&b1).unwrap();
        let sub = service.subscribe(&b1, "dev-ticket", "v-ticket").unwrap();

        // Await deterministic signal that capture tick 1 has sampled ticket and entered await
        tokio::time::timeout(std::time::Duration::from_secs(2), started_rx.recv())
            .await
            .expect("Capture must start")
            .expect("started channel open");

        // While tick 1 is inside capture await: close and recreate browser with SAME ID
        service.manager.remove_session(&b1);
        service
            .manager
            .register_session(CreateBrowserRequest {
                browser_id: Some(b1.clone()),
                workspace_id: Some("ws-1".into()),
                worktree_path: None,
                url: "https://example.com/recreated".into(),
                profile: None,
                zoom_factor: None,
                bounds: Some(LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 600.0,
                }),
                visible: Some(true),
            })
            .unwrap();

        let new_instance_id = service.manager.get_instance_id(&b1).unwrap();
        assert_ne!(
            old_instance_id, new_instance_id,
            "Recreated session has new instance_id"
        );
        assert_eq!(
            service.manager.get_state(&b1).unwrap().generation,
            1,
            "Recreated session restarts at generation 1"
        );

        // Now allow tick 1 to complete its capture await
        proceed_tx.send(()).await.unwrap();

        // Immediate unsubscribe to ensure tick 2 does not produce a frame
        // (we are specifically testing that tick 1's old frame is dropped!)
        let recv_frame =
            tokio::time::timeout(std::time::Duration::from_millis(100), frame_rx.recv()).await;
        // In tick 1, ticket mismatch occurred: instance_id changed! Frame MUST have been dropped!
        if let Ok(Ok(frame_bytes)) = recv_frame {
            let (_, metadata, _) =
                crate::browser::remote_bridge_protocol::decode_frame(&frame_bytes).unwrap();
            panic!(
                "Old capture must not be published! Received frame with browser_instance_id={}, ticket was {}",
                metadata.browser_instance_id, old_instance_id
            );
        }

        service.unsubscribe(&b1, &sub);
    }

    #[tokio::test]
    async fn test_r6_9_receiver_disconnect_stops_gui_capture() {
        let manager = BrowserManager::new();
        let broker = Arc::new(RemoteDriverBroker::new());
        let service = Arc::new(BrowserRemoteService::new(manager.clone(), broker));

        manager
            .register_session(CreateBrowserRequest {
                browser_id: Some("b-dc-1".into()),
                workspace_id: Some("ws-1".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();

        let _sub_id = service.subscribe("b-dc-1", "dev1", "view1").unwrap();
        assert!(service.is_producer_active("b-dc-1"));
        assert_eq!(service.active_capture_count(), 1);

        // Subscribe to frames
        let frame_rx = service.subscribe_frames("b-dc-1");

        // Allow producer to observe the connected receiver on a capture tick
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Now drop the frame receiver: client disconnected
        drop(frame_rx);

        // Wait bounded time for producer loop to detect receiver disconnect and halt
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        assert!(
            !service.is_producer_active("b-dc-1"),
            "Producer must stop when frame receivers disconnect"
        );
        assert_eq!(
            service.active_capture_count(),
            0,
            "Capture count must reach 0 on receiver disconnect"
        );
    }

    // unsubscribe locks subscribers and then producer_active. A producer stopping at the
    // same time must never hold producer_active while it waits for subscribers, or the two
    // threads deadlock.
    #[test]
    fn producer_stop_never_holds_producer_active_while_waiting_for_subscribers() {
        let (service, b1) = create_test_service();
        service.subscribe(&b1, "dev1", "v1").unwrap();
        assert_eq!(service.active_capture_count(), 1);

        // The unsubscribe side holds subscribers first.
        let subs_guard = service.subscribers_per_browser.lock();
        let stopper = service.producer_stopper();
        let id = b1.clone();
        let stop_thread = std::thread::spawn(move || stopper.stop(&id, true));

        // The count drops while stop holds producer_active, so once it is 0 stop has
        // finished with producer_active and moved on toward subscribers.
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while service.active_capture_count() != 0 {
            assert!(
                Instant::now() < deadline,
                "stop never updated producer_active"
            );
            std::thread::yield_now();
        }

        // The unsubscribe side's second lock must be free while stop waits.
        let active_guard = service
            .producer_active
            .try_lock_for(std::time::Duration::from_secs(5));
        let acquired = active_guard.is_some();
        drop(active_guard);
        drop(subs_guard);
        stop_thread.join().unwrap();
        assert!(
            acquired,
            "stop held producer_active while waiting for subscribers: lock-order deadlock"
        );
        assert_eq!(service.subscriber_count(&b1), 0);
    }

    // A snapshot whose native callback never arrives times out at once, so the producer
    // quarantines it and keeps the shared native-capture permit.
    struct NeverCallsBackSource {
        started_tx: tokio::sync::mpsc::UnboundedSender<()>,
    }

    impl BrowserSnapshotSource for NeverCallsBackSource {
        fn capture_snapshot<'a>(
            &'a self,
            _webview_label: &'a str,
            _options: SnapshotOptions,
        ) -> crate::BoxFuture<
            'a,
            Result<
                crate::browser::snapshot_source::BrowserSnapshot,
                ferryx_foundation::ipc_error::IpcError,
            >,
        > {
            Box::pin(async move {
                Err(ferryx_foundation::ipc_error::IpcError::new(
                    ferryx_foundation::ipc_error::IpcErrorCode::Unsupported,
                    "only the coordinated capture is used",
                ))
            })
        }

        fn take_snapshot_coordinated<'a>(
            &'a self,
            _webview_label: &'a str,
            _options: SnapshotOptions,
            coordinator: crate::browser::snapshot_source::SnapshotCallbackCoordinator,
        ) -> crate::BoxFuture<
            'a,
            Result<
                crate::browser::snapshot_source::BrowserSnapshot,
                ferryx_foundation::ipc_error::IpcError,
            >,
        > {
            Box::pin(async move {
                let rx = coordinator.attach_channel();
                let _ = self.started_tx.send(());
                crate::browser::snapshot_source::await_coordinator_completion(
                    &coordinator,
                    rx,
                    std::time::Duration::from_millis(1),
                )
                .await
            })
        }
    }

    #[tokio::test]
    async fn removed_session_frees_capture_slot_and_quarantined_permit() {
        let (service, b1) = create_test_service();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        service.set_snapshot_source(Arc::new(NeverCallsBackSource { started_tx }));

        let sub = service.subscribe(&b1, "dev-gone", "v-gone").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), started_rx.recv())
            .await
            .expect("capture must start")
            .expect("started channel open");

        // The webview goes away with its callback still outstanding.
        service.manager.remove_session(&b1);

        let permit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            service.native_capture_semaphore().acquire(),
        )
        .await
        .expect("the quarantined native-capture permit must be released once the session is gone")
        .expect("semaphore open");
        drop(permit);

        assert!(!service.is_producer_active(&b1));
        assert_eq!(service.active_capture_count(), 0);
        // The viewer is still known, so its unsubscribe completes normally.
        assert!(service.unsubscribe(&b1, &sub));
    }

    #[test]
    fn last_unsubscribe_of_a_closed_browser_releases_its_quarantined_capture() {
        let (service, b1) = create_test_service();
        let sub = service.subscribe(&b1, "dev-q", "v-q").unwrap();

        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (coordinator, _rx) =
            crate::browser::snapshot_source::SnapshotCallbackCoordinator::new();
        let flag = Arc::clone(&released);
        coordinator.set_permit_releaser(move || flag.store(true, Ordering::SeqCst));
        coordinator.mark_timed_out();
        service
            .quarantined_permits
            .lock()
            .insert(b1.clone(), coordinator);

        service.manager.remove_session(&b1);
        assert!(service.unsubscribe(&b1, &sub));

        assert!(released.load(Ordering::SeqCst));
        assert!(!service.quarantined_permits.lock().contains_key(&b1));
    }

    #[test]
    fn last_unsubscribe_of_a_live_browser_keeps_its_quarantined_capture() {
        let (service, b1) = create_test_service();
        let sub = service.subscribe(&b1, "dev-q", "v-q").unwrap();
        let (coordinator, _rx) =
            crate::browser::snapshot_source::SnapshotCallbackCoordinator::new();
        coordinator.mark_timed_out();
        service
            .quarantined_permits
            .lock()
            .insert(b1.clone(), coordinator);

        assert!(service.unsubscribe(&b1, &sub));
        // The webview is still alive, so its late callback still releases the permit.
        assert!(service.quarantined_permits.lock().contains_key(&b1));
    }

    // A capture error whose text mentions a timeout, but which is not the coordinator's
    // timeout, already completed and released its permit; it must not be quarantined.
    struct TimedOutTextErrorSource {
        started_tx: tokio::sync::mpsc::UnboundedSender<()>,
    }

    impl BrowserSnapshotSource for TimedOutTextErrorSource {
        fn capture_snapshot<'a>(
            &'a self,
            _webview_label: &'a str,
            _options: SnapshotOptions,
        ) -> crate::BoxFuture<
            'a,
            Result<
                crate::browser::snapshot_source::BrowserSnapshot,
                ferryx_foundation::ipc_error::IpcError,
            >,
        > {
            Box::pin(async move {
                Err(ferryx_foundation::ipc_error::IpcError::new(
                    ferryx_foundation::ipc_error::IpcErrorCode::Unsupported,
                    "only the coordinated capture is used",
                ))
            })
        }

        fn take_snapshot_coordinated<'a>(
            &'a self,
            _webview_label: &'a str,
            _options: SnapshotOptions,
            coordinator: crate::browser::snapshot_source::SnapshotCallbackCoordinator,
        ) -> crate::BoxFuture<
            'a,
            Result<
                crate::browser::snapshot_source::BrowserSnapshot,
                ferryx_foundation::ipc_error::IpcError,
            >,
        > {
            Box::pin(async move {
                let _ = self.started_tx.send(());
                let err = ferryx_foundation::ipc_error::IpcError::new(
                    ferryx_foundation::ipc_error::IpcErrorCode::BrowserScreenshotFailed,
                    "page load timed out",
                );
                let _ = coordinator.complete(Err(err.clone()));
                Err(err)
            })
        }
    }

    #[tokio::test]
    async fn capture_error_mentioning_timeout_is_not_quarantined() {
        let (service, b1) = create_test_service();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        service.set_snapshot_source(Arc::new(TimedOutTextErrorSource { started_tx }));

        let sub = service.subscribe(&b1, "dev-text", "v-text").unwrap();
        // The second capture starts only after the first tick decided whether to quarantine.
        for _ in 0..2 {
            tokio::time::timeout(std::time::Duration::from_secs(2), started_rx.recv())
                .await
                .expect("capture must start")
                .expect("started channel open");
        }
        assert!(
            !service.quarantined_permits.lock().contains_key(&b1),
            "a non-timeout capture error must not be quarantined"
        );
        service.unsubscribe(&b1, &sub);
    }

    #[tokio::test(start_paused = true)]
    async fn invisible_producer_wakes_immediately_on_visibility_notify() {
        use crate::browser::snapshot_source::{
            sample_valid_jpeg_bytes, BrowserSnapshot, FakeBrowserSnapshotSource,
            FakeSnapshotBehavior,
        };

        let (service, b1) = create_test_service();
        let source = Arc::new(FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::Fixed(
            BrowserSnapshot::new(
                sample_valid_jpeg_bytes(),
                SnapshotFormat::Jpeg { quality: 70 },
                800,
                600,
            ),
        )));
        service.set_snapshot_source(source);

        let mut frame_rx = service.subscribe_frames(&b1);
        let sub = service.subscribe(&b1, "dev-vis", "v-vis").unwrap();

        // First frame arrives while visible.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), frame_rx.recv())
            .await
            .expect("initial frame")
            .expect("channel open");

        // Hide the browser and advance virtual time into the invisible backoff park.
        service.manager.set_visible(&b1, false).unwrap();
        tokio::time::advance(std::time::Duration::from_millis(120)).await;
        tokio::task::yield_now().await;
        while frame_rx.try_recv().is_ok() {}

        // Make visible again and notify: must wake far before the 500ms fallback poll.
        service.manager.set_visible(&b1, true).unwrap();
        service.notify_visibility_changed();
        let resumed = tokio::time::timeout(std::time::Duration::from_millis(50), frame_rx.recv())
            .await
            .expect("notify_visibility_changed must wake parked producer immediately")
            .expect("channel open");
        assert!(!resumed.is_empty());

        service.unsubscribe(&b1, &sub);
    }

    #[tokio::test]
    async fn newly_joined_viewer_receives_cached_frame_immediately_on_static_page() {
        use crate::browser::snapshot_source::{
            sample_valid_jpeg_bytes, BrowserSnapshot, FakeBrowserSnapshotSource,
            FakeSnapshotBehavior,
        };

        let (service, b1) = create_test_service();
        let source = Arc::new(FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::Fixed(
            BrowserSnapshot::new(
                sample_valid_jpeg_bytes(),
                SnapshotFormat::Jpeg { quality: 70 },
                800,
                600,
            ),
        )));
        service.set_snapshot_source(source);

        let mut rx1 = service.subscribe_frames(&b1);
        let slow_profile = NegotiatedCaptureProfile {
            interval_ms: 5000,
            ..Default::default()
        };
        let (sub1, _) = service
            .subscribe_with_profile(&b1, "dev-1", "v-1", Some(slow_profile))
            .unwrap();

        // First viewer receives the initial frame and populates the cached frame.
        let initial = tokio::time::timeout(std::time::Duration::from_secs(1), rx1.recv())
            .await
            .expect("initial frame for viewer 1")
            .expect("channel open");
        assert!(!initial.is_empty());
        assert_eq!(
            service.latest_frame(&b1).as_deref(),
            Some(initial.as_slice())
        );

        // A second viewer joins while the producer is waiting on its 5 s interval:
        // it must receive the cached frame immediately (well under 100 ms).
        let mut rx2 = service.subscribe_frames(&b1);
        let sub2 = service.subscribe(&b1, "dev-2", "v-2").unwrap();
        let immediate = tokio::time::timeout(std::time::Duration::from_millis(100), rx2.recv())
            .await
            .expect("newly joined viewer must receive cached frame immediately")
            .expect("channel open");
        assert_eq!(immediate, initial);

        assert!(service.unsubscribe(&b1, &sub1));
        assert!(service.unsubscribe(&b1, &sub2));
        assert_eq!(
            service.latest_frame(&b1),
            None,
            "last unsubscribe clears cached frame"
        );
    }
}
