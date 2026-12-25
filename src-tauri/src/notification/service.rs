//! Notification dispatch orchestration.
//!
//! The service owns preflight and submission policy. Both the OS permission
//! query and the native submitter sit behind traits so command-level behavior
//! can be tested without ever displaying a real notification.

// allow: SIZE_OK — dispatch policy plus the ordering fence and their unit tests;
// the fence is backend state, so it belongs here rather than in a new module.

use super::model::{
    format_notification, ChattyPrompt, DispatchNotificationRequest, DispatchNotificationResult,
    NotificationContent, NotificationDispatchReason, NotificationPermissionRequestDto,
    NotificationPermissionStatusDto, NotificationProbeOutcome, NotificationProbeResult,
    NotificationSound, NotificationSource, NotificationTarget, CHATTY_THRESHOLD,
    CHATTY_WINDOW_SECS,
};
use super::permission::{platform_permission_provider, NotificationPermissionProvider};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Per-session rolling-window tracker for background notification bursts and mute state.
#[derive(Debug, Default)]
pub struct ChattyTracker {
    inner: parking_lot::Mutex<ChattyState>,
}

#[derive(Debug, Default)]
struct ChattyState {
    events: HashMap<String, VecDeque<u64>>,
    muted: HashSet<String>,
}

impl ChattyTracker {
    /// Record a background alert for `session_id` at `now_secs` (monotonic or epoch seconds).
    ///
    /// Returns `Some(ChattyPrompt)` once the rolling [`CHATTY_WINDOW_SECS`] window reaches or
    /// exceeds [`CHATTY_THRESHOLD`] alerts for that session.
    pub fn record_alert(&self, session_id: &str, now_secs: u64) -> Option<ChattyPrompt> {
        if session_id.trim().is_empty() {
            return None;
        }
        let mut state = self.inner.lock();
        let muted = state.muted.contains(session_id);
        let window = state.events.entry(session_id.to_string()).or_default();
        while window
            .front()
            .is_some_and(|ts| now_secs.saturating_sub(*ts) >= CHATTY_WINDOW_SECS)
        {
            window.pop_front();
        }
        window.push_back(now_secs);
        let count = window.len() as u32;
        if count >= CHATTY_THRESHOLD {
            Some(ChattyPrompt {
                session_id: session_id.to_string(),
                count,
                muted,
            })
        } else {
            None
        }
    }

    /// Mute or unmute background notifications for `session_id`.
    pub fn mute_session_notifications(&self, session_id: &str, muted: bool) {
        let mut state = self.inner.lock();
        if muted {
            state.muted.insert(session_id.to_string());
        } else {
            state.muted.remove(session_id);
        }
    }

    /// Whether background notifications for `session_id` are currently muted.
    pub fn is_session_muted(&self, session_id: &str) -> bool {
        self.inner.lock().muted.contains(session_id)
    }

    /// Current rolling-window alert count for `session_id` at `now_secs`.
    pub fn alert_count(&self, session_id: &str, now_secs: u64) -> u32 {
        let mut state = self.inner.lock();
        let Some(window) = state.events.get_mut(session_id) else {
            return 0;
        };
        while window
            .front()
            .is_some_and(|ts| now_secs.saturating_sub(*ts) >= CHATTY_WINDOW_SECS)
        {
            window.pop_front();
        }
        window.len() as u32
    }

    /// Drop burst history and mute state for `session_id`.
    pub fn clear_session(&self, session_id: &str) {
        let mut state = self.inner.lock();
        state.events.remove(session_id);
        state.muted.remove(session_id);
    }
}

/// Seam over the native notification backend.
///
/// Keeping submission behind a trait allows a fake backend in tests and a
/// future platform-specific silent adapter without changing the IPC contract.
pub trait NativeNotificationBackend: Send + Sync {
    fn submit(&self, content: &NotificationContent) -> Result<(), String>;

    /// Submit one notification the order fence already claimed for a sequence.
    ///
    /// `superseded` answers whether a withdrawal at or above this dispatch's sequence has settled
    /// since. A backend whose platform can only withdraw a banner it already holds a slot for
    /// (Linux) asks it *after* registering that slot and *before* showing, so a withdrawal that
    /// landed between the fence claim and the registration is honoured instead of leaving a
    /// banner the fence already records as withdrawn. Backends that cannot race this way keep the
    /// default, which is plain [`submit`](Self::submit).
    fn submit_fenced(
        &self,
        content: &NotificationContent,
        _superseded: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(), String> {
        self.submit(content)
    }

    /// Remove the delivered notification for `target`, if the platform can.
    ///
    /// Defaults to a no-op: a backend with no withdrawal primitive still has to
    /// satisfy the seam, and withdrawing something never delivered is not an
    /// error.
    fn withdraw(&self, _target: &NotificationTarget) -> Result<(), String> {
        Ok(())
    }
}

/// Maximum number of pane targets the order fence remembers.
const FENCE_CAPACITY: usize = 1024;

/// How long an identical banner still on screen absorbs a repeat for the same pane.
///
/// Every window arms its own settle timer and judges leadership from its own view, so two windows
/// can each believe they lead for a moment and dispatch the same completion. It stays below the
/// frontend's bell throttle, so two bells from one window are never merged.
const DUPLICATE_WINDOW: Duration = Duration::from_millis(900);

/// Run the show step of a fenced submit: the one check both the platform backend and the trace
/// backend must make between registering a banner slot and showing it.
///
/// `slot` is what the caller registered. A withdrawal that settled before that registration found
/// nothing to close, so a superseded dispatch releases the slot and shows nothing (`Ok(None)`). A
/// failed `show` releases it too.
pub(crate) fn show_unless_superseded<S, H>(
    slot: S,
    superseded: &(dyn Fn() -> bool + Send + Sync),
    release: impl FnOnce(S),
    show: impl FnOnce() -> Result<H, String>,
) -> Result<Option<(S, H)>, String> {
    if superseded() {
        release(slot);
        return Ok(None);
    }
    match show() {
        Ok(handle) => Ok(Some((slot, handle))),
        Err(error) => {
            release(slot);
            Err(error)
        }
    }
}

/// Fence key for one pane: `(workspace_id, session_id)`.
type TargetKey = (String, String);

fn target_key(target: &NotificationTarget) -> TargetKey {
    target.fence_key()
}

/// Recalls remembered per pane before the oldest folds into [`TargetFence::floor`].
const RECALL_PAGES: usize = 8;

/// One frontend page and its own count of intents. The count means nothing to another page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageOrder {
    pub window: String,
    pub generation: u64,
    pub seq: u64,
}

/// One dispatch or withdrawal: when it reached the backend, and its place within its own page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Intent {
    pub arrival: u64,
    pub page: Option<PageOrder>,
}

impl From<u64> for Intent {
    fn from(arrival: u64) -> Self {
        Self {
            arrival,
            page: None,
        }
    }
}

impl Intent {
    fn same_page(&self, other: &Self) -> bool {
        matches!((&self.page, &other.page), (Some(a), Some(b))
            if a.window == b.window && a.generation == b.generation)
    }

    /// Commands of one page may arrive in any order, so its own count decides between them.
    /// Intents of different pages, or without a page, are ordered by arrival.
    fn newer_than(&self, other: &Self) -> bool {
        match (&self.page, &other.page) {
            (Some(a), Some(b)) if self.same_page(other) => a.seq > b.seq,
            _ => self.arrival > other.arrival,
        }
    }
}

/// What this fence has settled for one pane target.
#[derive(Debug, Clone, Default)]
struct TargetFence {
    last_submitted: Intent,
    /// The newest withdrawal of each recent page.
    recalls: VecDeque<Intent>,
    /// Arrival of the newest withdrawal no longer held in `recalls`.
    floor: u64,
    /// The banner last shown for this pane and when; cleared by a withdrawal.
    shown: Option<(NotificationContent, Instant)>,
}

impl TargetFence {
    fn record_recall(&mut self, recall: &Intent) {
        let mut newest = recall.clone();
        if let Some(at) = self.recalls.iter().position(|held| held.same_page(recall)) {
            if let Some(held) = self.recalls.remove(at) {
                if held.newer_than(&newest) {
                    newest = held;
                }
            }
        }
        self.recalls.push_back(newest);
        if self.recalls.len() > RECALL_PAGES {
            if let Some(oldest) = self.recalls.pop_front() {
                self.floor = self.floor.max(oldest.arrival);
            }
        }
    }

    fn recalled(&self, dispatch: &Intent) -> bool {
        self.floor > dispatch.arrival
            || self
                .recalls
                .iter()
                .any(|recall| recall.newer_than(dispatch))
    }

    fn supersedes(&self, dispatch: &Intent) -> bool {
        !dispatch.newer_than(&self.last_submitted) || self.recalled(dispatch)
    }

    fn recall_arrival(&self) -> u64 {
        self.recalls
            .iter()
            .map(|recall| recall.arrival)
            .fold(self.floor, u64::max)
    }

    /// Highest arrival acted on for this target, dispatch or withdrawal.
    fn watermark(&self) -> u64 {
        self.last_submitted.arrival.max(self.recall_arrival())
    }

    /// True while a submitted prompt has not been withdrawn yet.
    fn is_live(&self) -> bool {
        self.last_submitted.arrival > 0 && !self.recalled(&self.last_submitted)
    }
}

/// Backend-owned sequence allocator and per-target ordering fence.
///
/// Native delivery runs on blocking threads, so a dispatch and the withdrawal
/// that superseded it can finish in either order. Allocating the sequence when
/// the intent is created and comparing it here lets a late stale operation be
/// dropped instead of resurrecting a prompt the user already dismissed or
/// deleting the newer prompt that replaced it.
#[derive(Debug)]
pub struct NotificationOrderFence {
    next_seq: AtomicU64,
    targets: parking_lot::Mutex<HashMap<TargetKey, TargetFence>>,
    /// One lock per pane, held from a fenced decision through the backend call it authorises.
    ///
    /// A withdrawal that released the watermark lock before closing the pane let a newer dispatch
    /// claim and show its banner in between, and the late close then deleted that newer banner.
    /// Per pane, so a slow native submit never delays another pane. Re-entrant so a backend may
    /// settle a withdrawal from inside its own fenced submit. Idle locks are dropped, so the map
    /// holds only panes with an operation in flight (plus the last few finished ones).
    delivery: parking_lot::Mutex<HashMap<TargetKey, Arc<parking_lot::ReentrantMutex<()>>>>,
}

impl Default for NotificationOrderFence {
    fn default() -> Self {
        Self {
            // 1-based: a fresh fence must start above every value a default
            // `TargetFence` holds, or the first dispatch would look stale.
            next_seq: AtomicU64::new(1),
            targets: parking_lot::Mutex::new(HashMap::new()),
            delivery: parking_lot::Mutex::new(HashMap::new()),
        }
    }
}

impl NotificationOrderFence {
    /// Allocate the sequence number for one dispatch or withdrawal.
    pub fn next_seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// The intent of a command arriving now, carrying its page's own stamp if it sent one.
    pub fn arrive(&self, page: Option<PageOrder>) -> Intent {
        Intent {
            arrival: self.next_seq(),
            page,
        }
    }

    /// The delivery lock for one pane. Locks nobody holds or waits on are pruned first.
    fn delivery_lock(&self, key: &TargetKey) -> Arc<parking_lot::ReentrantMutex<()>> {
        let mut locks = self.delivery.lock();
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(key.clone()).or_default())
    }

    /// Has a withdrawal that covers `intent` already settled for `key`?
    ///
    /// Asked by a backend after it registers its banner slot and before it shows: a `true` answer
    /// means the withdrawal found no slot to close, so this dispatch has to close its own.
    fn superseded(&self, key: &TargetKey, intent: &Intent) -> bool {
        self.targets
            .lock()
            .get(key)
            .is_some_and(|entry| entry.recalled(intent))
    }

    /// Record a withdrawal without a backend call, for tests that drive the ordering between the
    /// fence claim and the banner registration.
    #[cfg(test)]
    fn withdraw_for_test(&self, target: &NotificationTarget, seq: u64) {
        let mut targets = self.targets.lock();
        let entry = fence_entry(&mut targets, target_key(target));
        entry.record_recall(&seq.into());
        entry.shown = None;
    }
}

/// Insert-or-get the fence entry for `key`, keeping the map bounded.
///
/// At capacity, settled entries (submitted and already withdrawn) go first:
/// they can never block a future operation. If every entry is still live, the
/// entry with the smallest watermark is dropped because its window closed
/// longest ago.
fn fence_entry(targets: &mut HashMap<TargetKey, TargetFence>, key: TargetKey) -> &mut TargetFence {
    if !targets.contains_key(&key) && targets.len() >= FENCE_CAPACITY {
        // Withdrawal-only entries (`last_submitted_seq == 0`) stay: dropping one
        // would forget a watermark an older queued dispatch still has to lose to.
        targets.retain(|_, entry| entry.is_live() || entry.last_submitted.arrival == 0);
        if targets.len() >= FENCE_CAPACITY {
            let oldest = targets
                .iter()
                .min_by_key(|(_, entry)| entry.watermark())
                .map(|(oldest, _)| oldest.clone());
            if let Some(oldest) = oldest {
                targets.remove(&oldest);
            }
        }
    }
    targets.entry(key).or_default()
}

/// Preflight decision made before any submission is attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightDecision {
    Submit,
    Reject(NotificationDispatchReason),
}

/// Decide whether a dispatch may proceed for a given permission status.
///
/// Only an authoritative query can block: a non-authoritative `unknown` (every
/// current Windows/Linux build) is allowed through so those platforms keep
/// working, while macOS `denied`/`not-determined` short-circuit before the
/// backend can claim a bogus success.
pub fn preflight(status: &NotificationPermissionStatusDto) -> PreflightDecision {
    if !status.supported {
        return PreflightDecision::Reject(NotificationDispatchReason::Unsupported);
    }
    if status.is_blocked() {
        return PreflightDecision::Reject(NotificationDispatchReason::BlockedBySystem);
    }
    if status.needs_permission_request() {
        // Never prompt implicitly: the UI must ask via an explicit user action.
        return PreflightDecision::Reject(NotificationDispatchReason::PermissionRequired);
    }
    PreflightDecision::Submit
}

/// Notification domain service.
pub struct NotificationService {
    permissions: Box<dyn NotificationPermissionProvider>,
    backend: Box<dyn NativeNotificationBackend>,
    chatty: ChattyTracker,
}

impl NotificationService {
    pub fn new(
        permissions: Box<dyn NotificationPermissionProvider>,
        backend: Box<dyn NativeNotificationBackend>,
    ) -> Self {
        Self {
            permissions,
            backend,
            chatty: ChattyTracker::default(),
        }
    }

    /// Service wired to the real platform permission provider.
    pub fn with_platform_permissions(backend: Box<dyn NativeNotificationBackend>) -> Self {
        Self::new(platform_permission_provider(), backend)
    }

    /// Mute or unmute background notifications for `session_id`.
    pub fn mute_session_notifications(&self, session_id: &str, muted: bool) {
        self.chatty.mute_session_notifications(session_id, muted);
    }

    /// Whether background notifications for `session_id` are currently muted.
    pub fn is_session_muted(&self, session_id: &str) -> bool {
        self.chatty.is_session_muted(session_id)
    }

    /// Record a background alert for `session_id` at `now_secs` and return a
    /// [`ChattyPrompt`] once the rolling burst threshold is reached.
    pub fn record_background_alert_at(
        &self,
        session_id: &str,
        now_secs: u64,
    ) -> Option<ChattyPrompt> {
        self.chatty.record_alert(session_id, now_secs)
    }

    fn target_session_id(request: &DispatchNotificationRequest) -> Option<&str> {
        let target = request.target.as_ref()?;
        if target.mail.is_some() || target.session_id.trim().is_empty() {
            return None;
        }
        Some(target.session_id.as_str())
    }

    /// Dispatch a notification while tracking per-session background bursts at `now_secs`.
    pub fn dispatch_with_chatty_at(
        &self,
        request: &DispatchNotificationRequest,
        now_secs: u64,
    ) -> DispatchNotificationResult {
        if let Some(session_id) = Self::target_session_id(request) {
            if self.is_session_muted(session_id) {
                return DispatchNotificationResult::muted();
            }
        }
        let result = self.dispatch(request);
        if !result.submitted {
            return result;
        }
        let prompt = Self::target_session_id(request)
            .and_then(|session_id| self.chatty.record_alert(session_id, now_secs));
        result.with_chatty_prompt(prompt)
    }

    pub fn permission_status(&self) -> NotificationPermissionStatusDto {
        self.permissions.status()
    }

    /// Explicit, user-initiated authorization request.
    pub fn request_permission(&self) -> NotificationPermissionRequestDto {
        self.permissions.request()
    }

    /// Format, preflight, and submit one notification.
    pub fn dispatch(&self, request: &DispatchNotificationRequest) -> DispatchNotificationResult {
        if let Some(session_id) = Self::target_session_id(request) {
            if self.is_session_muted(session_id) {
                return DispatchNotificationResult::muted();
            }
        }
        let status = self.permissions.status();
        if let PreflightDecision::Reject(reason) = preflight(&status) {
            return DispatchNotificationResult::rejected(reason);
        }

        let content = format_notification(request);
        match self.backend.submit(&content) {
            Ok(()) => DispatchNotificationResult::submitted(),
            Err(error) => {
                tracing::warn!("native notification submission failed: {error}");
                DispatchNotificationResult::rejected(NotificationDispatchReason::BackendError)
            }
        }
    }

    /// Report readiness, optionally submitting one visible test notification.
    ///
    /// Reports `submitted`, never `visibly-delivered`: Focus and
    /// Do-Not-Disturb can suppress a banner with no signal back to rorca.
    pub fn probe_delivery(
        &self,
        send_test: bool,
        sound: NotificationSound,
    ) -> NotificationProbeResult {
        let status = self.permissions.status();

        let outcome = match preflight(&status) {
            PreflightDecision::Reject(NotificationDispatchReason::BlockedBySystem) => {
                NotificationProbeOutcome::BlockedBySystem
            }
            PreflightDecision::Reject(NotificationDispatchReason::PermissionRequired) => {
                NotificationProbeOutcome::PermissionRequired
            }
            PreflightDecision::Reject(NotificationDispatchReason::Unsupported) => {
                NotificationProbeOutcome::Unsupported
            }
            PreflightDecision::Reject(NotificationDispatchReason::BackendError) => {
                NotificationProbeOutcome::Failed
            }
            PreflightDecision::Submit => NotificationProbeOutcome::Ready,
        };

        if outcome != NotificationProbeOutcome::Ready || !send_test {
            return NotificationProbeResult {
                outcome,
                status,
                test_submitted: false,
            };
        }

        let content = format_notification(&DispatchNotificationRequest {
            source: NotificationSource::Test,
            sound,
            ..Default::default()
        });

        match self.backend.submit(&content) {
            Ok(()) => NotificationProbeResult {
                outcome: NotificationProbeOutcome::Submitted,
                status,
                test_submitted: true,
            },
            Err(error) => {
                tracing::warn!("notification probe submission failed: {error}");
                NotificationProbeResult {
                    outcome: NotificationProbeOutcome::Failed,
                    status,
                    test_submitted: false,
                }
            }
        }
    }

    /// Format, preflight, and submit one notification under the order fence.
    ///
    /// `seq` must be allocated by [`NotificationOrderFence::next_seq`] when the
    /// intent is created, not when the blocking work starts. A dispatch older
    /// than anything the fence already settled for the same pane is dropped:
    /// either a newer prompt replaced it or the user already dismissed it, and
    /// resubmitting would resurrect a banner the app has moved past.
    pub fn dispatch_sequenced(
        &self,
        request: &DispatchNotificationRequest,
        fence: &NotificationOrderFence,
        intent: impl Into<Intent>,
    ) -> DispatchNotificationResult {
        let intent = intent.into();
        if let Some(session_id) = Self::target_session_id(request) {
            if self.is_session_muted(session_id) {
                return DispatchNotificationResult::muted();
            }
        }
        let key = request.target.as_ref().map(target_key);
        if let Some(key) = &key {
            let targets = fence.targets.lock();
            if targets
                .get(key)
                .is_some_and(|entry| entry.supersedes(&intent))
            {
                return DispatchNotificationResult::suppressed();
            }
        }

        let status = self.permissions.status();
        if let PreflightDecision::Reject(reason) = preflight(&status) {
            return DispatchNotificationResult::rejected(reason);
        }

        let content = format_notification(request);
        // The claim and the banner it authorises form one critical section, so no withdrawal can
        // settle between them and then close a banner newer than itself.
        let lock = key.as_ref().map(|key| fence.delivery_lock(key));
        let _delivery = lock.as_ref().map(|lock| lock.lock());
        if let Some(key) = &key {
            // Re-check and claim the sequence under the lock so the submit
            // below can never be ordered behind a withdrawal that already
            // settled, and a later dispatch can never claim a lower sequence.
            let mut targets = fence.targets.lock();
            let entry = fence_entry(&mut targets, key.clone());
            if entry.supersedes(&intent) {
                return DispatchNotificationResult::suppressed();
            }
            entry.last_submitted = intent.clone();
            if entry
                .shown
                .as_ref()
                .is_some_and(|(shown, at)| *shown == content && at.elapsed() < DUPLICATE_WINDOW)
            {
                // The banner this request asks for is already on screen.
                return DispatchNotificationResult::submitted();
            }
        }

        // A withdrawal can settle between that claim and the backend's banner registration, and a
        // slot registered after it would never be closed. The backend re-asks this once its slot
        // exists and before the banner is shown.
        let superseded = || match &key {
            Some(key) => fence.superseded(key, &intent),
            None => false,
        };

        match self.backend.submit_fenced(&content, &superseded) {
            Ok(()) => {
                if let Some(key) = &key {
                    let mut targets = fence.targets.lock();
                    if let Some(entry) = targets.get_mut(key) {
                        if !entry.recalled(&intent) {
                            entry.shown = Some((content.clone(), Instant::now()));
                        }
                    }
                }
                DispatchNotificationResult::submitted()
            }
            Err(error) => {
                tracing::warn!("native notification submission failed: {error}");
                DispatchNotificationResult::rejected(NotificationDispatchReason::BackendError)
            }
        }
    }

    /// Remove the delivered notification for `target` under the order fence.
    ///
    /// Deliberately runs no permission preflight: the banner is already on
    /// screen, and revocation of alerts does not make it disappear. A
    /// withdrawal older than a prompt the fence already accepted is dropped, so
    /// a late stale recall cannot delete the newer prompt that replaced it.
    pub fn withdraw_sequenced(
        &self,
        target: &NotificationTarget,
        fence: &NotificationOrderFence,
        intent: impl Into<Intent>,
    ) -> Result<(), String> {
        let intent = intent.into();
        // Held through the backend call: a dispatch claimed after this withdrawal settled shows
        // only once the pane is closed, so this recall can never delete the newer banner.
        let key = target_key(target);
        let lock = fence.delivery_lock(&key);
        let _delivery = lock.lock();
        {
            let mut targets = fence.targets.lock();
            let entry = fence_entry(&mut targets, key);
            // Recorded even when the live banner is newer: an older dispatch may still arrive.
            entry.record_recall(&intent);
            if entry.last_submitted.newer_than(&intent) {
                return Ok(());
            }
            entry.shown = None;
        }
        self.backend.withdraw(target)
    }

    /// Withdraw the delivered notification for `target` without ordering.
    pub fn withdraw(&self, target: &NotificationTarget) -> Result<(), String> {
        self.backend.withdraw(target)
    }
}

impl std::fmt::Debug for NotificationService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationService")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::notification::model::{NotificationAuthorization, NotificationPlatform};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Permission provider returning a scripted status.
    pub struct FakePermissionProvider {
        pub status: NotificationPermissionStatusDto,
        pub request_calls: Arc<AtomicUsize>,
    }

    impl FakePermissionProvider {
        pub fn new(status: NotificationPermissionStatusDto) -> Self {
            Self {
                status,
                request_calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl NotificationPermissionProvider for FakePermissionProvider {
        fn status(&self) -> NotificationPermissionStatusDto {
            self.status.clone()
        }

        fn request(&self) -> NotificationPermissionRequestDto {
            self.request_calls.fetch_add(1, Ordering::SeqCst);
            NotificationPermissionRequestDto {
                granted: self.status.authorization == NotificationAuthorization::Authorized,
                status: self.status.clone(),
                error: None,
            }
        }
    }

    /// Backend recording submissions instead of showing notifications.
    #[derive(Default)]
    pub struct FakeBackend {
        pub submissions: Mutex<Vec<NotificationContent>>,
        pub withdrawn: Mutex<Vec<NotificationTarget>>,
        pub fail_with: Option<String>,
    }

    impl FakeBackend {
        pub fn failing(message: &str) -> Self {
            Self {
                submissions: Mutex::new(Vec::new()),
                withdrawn: Mutex::new(Vec::new()),
                fail_with: Some(message.to_string()),
            }
        }

        pub fn count(&self) -> usize {
            self.submissions.lock().expect("submissions lock").len()
        }

        pub fn withdrawn_count(&self) -> usize {
            self.withdrawn.lock().expect("withdrawn lock").len()
        }

        pub fn first_title(&self) -> Option<String> {
            self.submissions
                .lock()
                .expect("submissions lock")
                .first()
                .map(|content| content.title.clone())
        }

        pub fn first_body(&self) -> Option<String> {
            self.submissions
                .lock()
                .expect("submissions lock")
                .first()
                .map(|content| content.body.clone())
        }
    }

    impl NativeNotificationBackend for Arc<FakeBackend> {
        fn submit(&self, content: &NotificationContent) -> Result<(), String> {
            if let Some(error) = &self.fail_with {
                return Err(error.clone());
            }
            self.submissions
                .lock()
                .expect("submissions lock")
                .push(content.clone());
            Ok(())
        }

        fn withdraw(&self, target: &NotificationTarget) -> Result<(), String> {
            self.withdrawn
                .lock()
                .expect("withdrawn lock")
                .push(target.clone());
            Ok(())
        }
    }

    /// Authoritative macOS-shaped status for a given authorization value.
    pub fn macos_status(
        authorization: NotificationAuthorization,
    ) -> NotificationPermissionStatusDto {
        NotificationPermissionStatusDto {
            platform: NotificationPlatform::Macos,
            supported: true,
            authorization,
            alerts_enabled: Some(authorization == NotificationAuthorization::Authorized),
            sounds_enabled: Some(authorization == NotificationAuthorization::Authorized),
            badges_enabled: Some(authorization == NotificationAuthorization::Authorized),
            requested: authorization != NotificationAuthorization::NotDetermined,
            authoritative: true,
            can_open_settings: true,
        }
    }

    /// Service backed entirely by fakes.
    pub fn service_with(
        status: NotificationPermissionStatusDto,
        backend: Arc<FakeBackend>,
    ) -> NotificationService {
        NotificationService::new(
            Box::new(FakePermissionProvider::new(status)),
            Box::new(backend),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::notification::model::{NotificationAuthorization, NotificationPlatform};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn agent_request() -> DispatchNotificationRequest {
        DispatchNotificationRequest {
            source: NotificationSource::AgentTaskComplete,
            agent_label: Some("Claude".into()),
            worktree_label: Some("feat/login".into()),
            ..Default::default()
        }
    }

    #[test]
    fn authorized_status_submits_exactly_one_notification() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );

        let result = service.dispatch(&agent_request());

        assert!(result.submitted);
        assert!(result.reason.is_none());
        assert_eq!(backend.count(), 1);
        assert_eq!(backend.first_title().as_deref(), Some("Claude finished"));
        assert_eq!(backend.first_body().as_deref(), Some("feat/login"));
    }

    #[test]
    fn denied_macos_status_blocks_before_submitting() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Denied),
            Arc::clone(&backend),
        );

        let result = service.dispatch(&agent_request());

        assert!(!result.submitted);
        assert_eq!(
            result.reason,
            Some(NotificationDispatchReason::BlockedBySystem)
        );
        // Critical: the backend must never be reached when the OS denied us.
        assert_eq!(backend.count(), 0);
    }

    #[test]
    fn not_determined_returns_permission_required_without_implicit_prompt() {
        let backend = Arc::new(FakeBackend::default());
        let provider =
            FakePermissionProvider::new(macos_status(NotificationAuthorization::NotDetermined));
        let request_calls = Arc::clone(&provider.request_calls);
        let service = NotificationService::new(Box::new(provider), Box::new(Arc::clone(&backend)));

        let result = service.dispatch(&agent_request());

        assert_eq!(
            result.reason,
            Some(NotificationDispatchReason::PermissionRequired)
        );
        assert_eq!(backend.count(), 0);
        // A background event must never trigger a permission prompt.
        assert_eq!(request_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn backend_failure_is_reported_as_a_structured_reason() {
        let backend = Arc::new(FakeBackend::failing("dbus unavailable"));
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );

        let result = service.dispatch(&agent_request());

        assert!(!result.submitted);
        assert_eq!(
            result.reason,
            Some(NotificationDispatchReason::BackendError)
        );
    }

    #[test]
    fn provisional_authorization_is_allowed_to_dispatch() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Provisional),
            Arc::clone(&backend),
        );

        assert!(service.dispatch(&agent_request()).submitted);
        assert_eq!(backend.count(), 1);
    }

    #[test]
    fn non_authoritative_unknown_status_still_dispatches() {
        // Windows/Linux report unknown; they must keep working rather than
        // being blocked by the absence of an authoritative query.
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            NotificationPermissionStatusDto::non_authoritative(NotificationPlatform::Linux, false),
            Arc::clone(&backend),
        );

        assert!(service.dispatch(&agent_request()).submitted);
        assert_eq!(backend.count(), 1);
    }

    #[test]
    fn unsupported_platform_rejects_dispatch() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            NotificationPermissionStatusDto::unsupported(NotificationPlatform::Other),
            Arc::clone(&backend),
        );

        let result = service.dispatch(&agent_request());

        assert_eq!(result.reason, Some(NotificationDispatchReason::Unsupported));
        assert_eq!(backend.count(), 0);
    }

    #[test]
    fn dispatched_content_is_sanitized_before_reaching_the_backend() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );

        service.dispatch(&DispatchNotificationRequest {
            source: NotificationSource::TerminalBell,
            worktree_label: Some("feat/login".into()),
            terminal_title: Some("run\u{1b}[31m\ntest".into()),
            ..Default::default()
        });

        let body = backend.first_body().expect("submitted body");
        assert!(!body.contains('\n'));
        assert!(!body.contains('\u{1b}'));
    }

    #[test]
    fn probe_without_test_reports_ready_and_sends_nothing() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );

        let probe = service.probe_delivery(false, NotificationSound::System);

        assert_eq!(probe.outcome, NotificationProbeOutcome::Ready);
        assert!(!probe.test_submitted);
        assert_eq!(backend.count(), 0);
    }

    #[test]
    fn probe_with_test_submits_exactly_one_test_notification() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );

        let probe = service.probe_delivery(true, NotificationSound::System);

        assert_eq!(probe.outcome, NotificationProbeOutcome::Submitted);
        assert!(probe.test_submitted);
        assert_eq!(backend.count(), 1);
        assert_eq!(
            backend.first_title().as_deref(),
            Some("Ferryx notifications are working")
        );
    }

    #[test]
    fn probe_reports_blocked_without_sending_a_test() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Denied),
            Arc::clone(&backend),
        );

        let probe = service.probe_delivery(true, NotificationSound::System);

        assert_eq!(probe.outcome, NotificationProbeOutcome::BlockedBySystem);
        assert!(!probe.test_submitted);
        assert_eq!(backend.count(), 0);
        // The UI needs this to offer "Open System Settings".
        assert!(probe.status.can_open_settings);
    }

    #[test]
    fn probe_reports_permission_required_without_prompting() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::NotDetermined),
            Arc::clone(&backend),
        );

        let probe = service.probe_delivery(true, NotificationSound::System);

        assert_eq!(probe.outcome, NotificationProbeOutcome::PermissionRequired);
        assert!(!probe.test_submitted);
        assert_eq!(backend.count(), 0);
    }

    #[test]
    fn probe_failure_reports_failed_not_submitted() {
        let backend = Arc::new(FakeBackend::failing("backend down"));
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );

        let probe = service.probe_delivery(true, NotificationSound::System);

        assert_eq!(probe.outcome, NotificationProbeOutcome::Failed);
        assert!(!probe.test_submitted);
    }

    #[test]
    fn preflight_decisions_cover_every_authorization_state() {
        assert_eq!(
            preflight(&macos_status(NotificationAuthorization::Authorized)),
            PreflightDecision::Submit
        );
        assert_eq!(
            preflight(&macos_status(NotificationAuthorization::Provisional)),
            PreflightDecision::Submit
        );
        assert_eq!(
            preflight(&macos_status(NotificationAuthorization::Denied)),
            PreflightDecision::Reject(NotificationDispatchReason::BlockedBySystem)
        );
        assert_eq!(
            preflight(&macos_status(NotificationAuthorization::NotDetermined)),
            PreflightDecision::Reject(NotificationDispatchReason::PermissionRequired)
        );
        assert_eq!(
            preflight(&macos_status(NotificationAuthorization::Unknown)),
            PreflightDecision::Submit
        );
    }

    #[test]
    fn non_authoritative_denied_does_not_block() {
        // A denied value without an authoritative query is a guess and must
        // not silently suppress notifications.
        let mut status = macos_status(NotificationAuthorization::Denied);
        status.authoritative = false;

        assert_eq!(preflight(&status), PreflightDecision::Submit);
    }

    #[test]
    fn explicit_permission_request_reaches_the_provider_once() {
        let provider =
            FakePermissionProvider::new(macos_status(NotificationAuthorization::Authorized));
        let request_calls = Arc::clone(&provider.request_calls);
        let service = NotificationService::new(
            Box::new(provider),
            Box::new(Arc::new(FakeBackend::default())),
        );

        let result = service.request_permission();

        assert!(result.granted);
        assert_eq!(request_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn permission_status_passes_through_the_provider_value() {
        let service = service_with(
            macos_status(NotificationAuthorization::Denied),
            Arc::new(FakeBackend::default()),
        );

        let status = service.permission_status();

        assert_eq!(status.authorization, NotificationAuthorization::Denied);
        assert!(status.is_blocked());
    }

    // -----------------------------------------------------------------------
    // Sequenced dispatch and withdrawal
    // -----------------------------------------------------------------------

    fn targeted_request(workspace_id: &str, session_id: &str) -> DispatchNotificationRequest {
        DispatchNotificationRequest {
            source: NotificationSource::AgentTaskComplete,
            agent_label: Some("Claude".into()),
            target: Some(NotificationTarget {
                workspace_id: workspace_id.into(),
                session_id: session_id.into(),
                mail: None,
            }),
            ..Default::default()
        }
    }

    fn target_of(workspace_id: &str, session_id: &str) -> NotificationTarget {
        NotificationTarget {
            workspace_id: workspace_id.into(),
            session_id: session_id.into(),
            mail: None,
        }
    }

    #[test]
    fn withdrawal_reaches_the_backend_without_permission_preflight() {
        // The banner is already on screen; revoking alerts later does not make
        // it disappear, so withdrawal must not consult the permission status.
        for status in [
            macos_status(NotificationAuthorization::Denied),
            macos_status(NotificationAuthorization::NotDetermined),
            NotificationPermissionStatusDto::unsupported(NotificationPlatform::Other),
        ] {
            let backend = Arc::new(FakeBackend::default());
            let service = service_with(status.clone(), Arc::clone(&backend));
            let fence = NotificationOrderFence::default();
            let target = target_of("ws-1", "fe-1");

            let outcome = service.withdraw_sequenced(&target, &fence, fence.next_seq());

            assert_eq!(outcome, Ok(()), "status {status:?}");
            assert_eq!(backend.withdrawn_count(), 1, "status {status:?}");
            assert_eq!(backend.count(), 0, "status {status:?}");
        }
    }

    #[test]
    fn late_stale_dispatch_does_not_resurrect_a_settled_pane() {
        // Blocking threads can finish in any order: the newest prompt lands
        // first, then the withdrawal that superseded the middle one, then the
        // oldest dispatch. The oldest must be dropped, and the withdrawal must
        // not delete the prompt that is still live.
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );
        let fence = NotificationOrderFence::default();
        let request = targeted_request("ws-1", "fe-1");
        let target = target_of("ws-1", "fe-1");
        let seq1 = fence.next_seq();
        let seq2 = fence.next_seq();
        let seq3 = fence.next_seq();

        let newest = service.dispatch_sequenced(&request, &fence, seq3);
        let stale_withdraw = service.withdraw_sequenced(&target, &fence, seq2);
        let oldest = service.dispatch_sequenced(&request, &fence, seq1);

        assert!(newest.submitted);
        assert_eq!(stale_withdraw, Ok(()));
        assert_eq!(oldest, DispatchNotificationResult::suppressed());
        assert_eq!(backend.count(), 1);
        assert_eq!(backend.withdrawn_count(), 0);
    }

    #[test]
    fn withdrawal_that_finished_first_suppresses_the_stale_dispatch() {
        // The reverse race: the recall settles before the dispatch it
        // supersedes even starts. Submitting would show a banner the user has
        // already dismissed.
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );
        let fence = NotificationOrderFence::default();
        let request = targeted_request("ws-1", "fe-1");
        let target = target_of("ws-1", "fe-1");
        let seq1 = fence.next_seq();
        let seq2 = fence.next_seq();

        assert_eq!(service.withdraw_sequenced(&target, &fence, seq2), Ok(()));
        let stale = service.dispatch_sequenced(&request, &fence, seq1);

        assert_eq!(stale, DispatchNotificationResult::suppressed());
        assert_eq!(backend.count(), 0);
    }

    #[test]
    fn sequences_allocated_after_a_withdrawal_still_deliver_and_withdraw() {
        // A reloaded frontend keeps the same backend-owned allocator, so new
        // sequences are always above everything the fence already settled.
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );
        let fence = NotificationOrderFence::default();
        let request = targeted_request("ws-1", "fe-1");
        let target = target_of("ws-1", "fe-1");

        assert_eq!(
            service.withdraw_sequenced(&target, &fence, fence.next_seq()),
            Ok(())
        );
        let delivered = service.dispatch_sequenced(&request, &fence, fence.next_seq());
        let withdrawn = service.withdraw_sequenced(&target, &fence, fence.next_seq());

        assert!(delivered.submitted);
        assert_eq!(withdrawn, Ok(()));
        assert_eq!(backend.count(), 1);
        assert_eq!(backend.withdrawn_count(), 2);
    }

    #[test]
    fn withdrawal_keeps_delegating_through_the_unordered_path() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );
        let target = target_of("ws-1", "fe-1");

        assert_eq!(service.withdraw(&target), Ok(()));
        assert_eq!(backend.withdrawn_count(), 1);
    }

    #[test]
    fn a_withdrawal_that_settles_before_the_banner_shows_suppresses_it() {
        // The fence claims the dispatch, then a withdrawal settles, then the backend registers its
        // banner slot. Without the post-register check the banner would outlive the fence.
        struct RacingBackend {
            fence: Arc<NotificationOrderFence>,
            target: NotificationTarget,
            seq: u64,
            shown: Arc<AtomicUsize>,
        }
        impl NativeNotificationBackend for RacingBackend {
            fn submit(&self, _content: &NotificationContent) -> Result<(), String> {
                self.shown.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn submit_fenced(
                &self,
                _content: &NotificationContent,
                superseded: &(dyn Fn() -> bool + Send + Sync),
            ) -> Result<(), String> {
                // The withdrawal lands exactly between the fence claim and this registration.
                self.fence.withdraw_for_test(&self.target, self.seq + 1);
                show_unless_superseded((), superseded, drop, || self.submit(_content)).map(drop)
            }
        }

        let shown = Arc::new(AtomicUsize::new(0));
        let fence = Arc::new(NotificationOrderFence::default());
        let target = target_of("ws-1", "fe-1");
        let request = targeted_request("ws-1", "fe-1");
        let seq = fence.next_seq();
        let backend = RacingBackend {
            fence: Arc::clone(&fence),
            target: target.clone(),
            seq,
            shown: Arc::clone(&shown),
        };
        let service = NotificationService::new(
            Box::new(FakePermissionProvider::new(macos_status(
                NotificationAuthorization::Authorized,
            ))),
            Box::new(backend),
        );

        let result = service.dispatch_sequenced(&request, &fence, seq);

        assert!(result.submitted, "a withdrawn dispatch is not a failure");
        assert_eq!(
            shown.load(Ordering::SeqCst),
            0,
            "the banner was never shown"
        );
    }

    #[test]
    fn an_unwithdrawn_dispatch_still_shows_through_the_fenced_seam() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );
        let fence = NotificationOrderFence::default();

        let result =
            service.dispatch_sequenced(&targeted_request("ws-1", "fe-1"), &fence, fence.next_seq());

        assert!(result.submitted);
        assert_eq!(backend.count(), 1, "the default seam forwards to submit");
    }

    /// Blocks the submit of one pane until the test releases it.
    struct GatedBackend {
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        inner: Arc<FakeBackend>,
    }
    impl NativeNotificationBackend for GatedBackend {
        fn submit(&self, content: &NotificationContent) -> Result<(), String> {
            if content
                .target
                .as_ref()
                .is_some_and(|t| t.session_id == "slow")
            {
                self.entered.send(()).expect("test waits for entry");
                self.release
                    .lock()
                    .expect("release lock")
                    .recv()
                    .expect("test releases the submit");
            }
            self.inner.submit(content)
        }
        fn withdraw(&self, target: &NotificationTarget) -> Result<(), String> {
            self.inner.withdraw(target)
        }
    }

    #[test]
    fn a_slow_submit_does_not_block_another_pane() {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done) = std::sync::mpsc::channel();
        let inner = Arc::new(FakeBackend::default());
        let service = Arc::new(NotificationService::new(
            Box::new(FakePermissionProvider::new(macos_status(
                NotificationAuthorization::Authorized,
            ))),
            Box::new(GatedBackend {
                entered: entered_tx,
                release: std::sync::Mutex::new(release_rx),
                inner: Arc::clone(&inner),
            }),
        ));
        let fence = Arc::new(NotificationOrderFence::default());
        let slow = {
            let (service, fence) = (Arc::clone(&service), Arc::clone(&fence));
            let seq = fence.next_seq();
            std::thread::spawn(move || {
                service.dispatch_sequenced(&targeted_request("ws", "slow"), &fence, seq)
            })
        };
        entered.recv().expect("slow submit started");
        let other = {
            let (service, fence) = (Arc::clone(&service), Arc::clone(&fence));
            std::thread::spawn(move || {
                let result =
                    service.withdraw_sequenced(&target_of("ws", "other"), &fence, fence.next_seq());
                done_tx.send(result).expect("test waits for the recall");
            })
        };
        // Bounded so a global lock fails the test instead of hanging it.
        let recalled = done.recv_timeout(Duration::from_secs(10));
        release.send(()).expect("release the slow submit");
        assert_eq!(recalled.expect("recall ran during the slow submit"), Ok(()));
        other.join().expect("recall thread");
        assert!(slow.join().expect("slow thread").submitted);
        // Idle pane locks are not retained.
        drop(fence.delivery_lock(&("ws".into(), "third".into())));
        assert_eq!(fence.delivery.lock().len(), 1);
    }

    #[test]
    fn a_repeat_of_the_live_banner_is_shown_once_until_it_is_withdrawn() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );
        let fence = NotificationOrderFence::default();
        let request = targeted_request("ws-1", "fe-1");
        let dispatch = || service.dispatch_sequenced(&request, &fence, fence.next_seq());

        // Two windows dispatching one completion.
        assert!(dispatch().submitted);
        assert!(dispatch().submitted);
        assert_eq!(backend.count(), 1);

        // After a recall the same content is a new banner.
        service
            .withdraw_sequenced(&target_of("ws-1", "fe-1"), &fence, fence.next_seq())
            .expect("withdraw");
        assert!(dispatch().submitted);
        assert_eq!(backend.count(), 2);
    }

    #[test]
    fn a_failed_show_releases_the_registered_slot() {
        let released = std::cell::Cell::new(0);
        let result = show_unless_superseded::<u8, ()>(
            7,
            &|| false,
            |slot| released.set(slot),
            || Err("boom".into()),
        );
        assert_eq!(result, Err("boom".into()));
        assert_eq!(released.get(), 7);
    }

    #[test]
    fn fence_prunes_settled_targets_before_live_ones_at_capacity() {
        // An unbounded map would grow with every pane ever notified. Settled
        // entries go first: they can never block a future operation.
        let mut targets: HashMap<TargetKey, TargetFence> = HashMap::new();
        for index in 0..FENCE_CAPACITY {
            let key = (format!("ws-{index}"), "fe".to_string());
            targets.insert(
                key,
                TargetFence {
                    last_submitted: Intent::from(index as u64 + 1),
                    recalls: VecDeque::from([Intent::from(index as u64 + 2)]),
                    floor: 0,
                    shown: None,
                },
            );
        }
        let live_key = ("ws-live".to_string(), "fe".to_string());
        targets.insert(
            live_key.clone(),
            TargetFence {
                last_submitted: Intent::from(1),
                recalls: VecDeque::new(),
                floor: 0,
                shown: None,
            },
        );

        let entry = fence_entry(&mut targets, ("ws-new".to_string(), "fe".to_string()));

        assert_eq!(entry.last_submitted.arrival, 0);
        assert!(targets.contains_key(&live_key));
        assert_eq!(targets.len(), 2);
    }

    #[test]
    fn fence_keeps_withdrawal_only_watermarks_at_capacity() {
        let mut targets: HashMap<TargetKey, TargetFence> = HashMap::new();
        for index in 0..FENCE_CAPACITY - 1 {
            targets.insert(
                (format!("ws-{index}"), "fe".to_string()),
                TargetFence {
                    last_submitted: Intent::from(index as u64 + 1),
                    recalls: VecDeque::from([Intent::from(index as u64 + 2)]),
                    floor: 0,
                    shown: None,
                },
            );
        }
        let withdrawn_key = ("ws-withdrawn".to_string(), "fe".to_string());
        targets.insert(
            withdrawn_key.clone(),
            TargetFence {
                last_submitted: Intent::from(0),
                recalls: VecDeque::from([Intent::from(9_999)]),
                floor: 0,
                shown: None,
            },
        );

        fence_entry(&mut targets, ("ws-new".to_string(), "fe".to_string()));

        assert_eq!(
            targets.get(&withdrawn_key).map(TargetFence::recall_arrival),
            Some(9_999)
        );
        assert_eq!(targets.len(), 2);
    }

    #[test]
    fn chatty_burst_triggers_at_threshold_and_mute_suppresses_next_alert() {
        let backend = Arc::new(FakeBackend::default());
        let service = service_with(
            macos_status(NotificationAuthorization::Authorized),
            Arc::clone(&backend),
        );
        let request = targeted_request("ws-1", "s1");

        // Alerts 1..=9 stay below CHATTY_THRESHOLD (10).
        for i in 0..9 {
            let res = service.dispatch_with_chatty_at(&request, 1_000 + i);
            assert!(res.submitted);
            assert!(!res.muted);
            assert!(res.chatty_prompt.is_none());
        }

        // Alert #10 inside the 60s window fires ChattyPrompt.
        let tenth = service.dispatch_with_chatty_at(&request, 1_030);
        assert!(tenth.submitted);
        assert_eq!(
            tenth.chatty_prompt,
            Some(ChattyPrompt {
                session_id: "s1".into(),
                count: CHATTY_THRESHOLD,
                muted: false,
            })
        );
        assert_eq!(backend.count(), 10);

        // One-click mute suppresses alert #11 without touching the backend.
        service.mute_session_notifications("s1", true);
        assert!(service.is_session_muted("s1"));
        let eleventh = service.dispatch_with_chatty_at(&request, 1_031);
        assert!(!eleventh.submitted);
        assert!(eleventh.muted);
        assert_eq!(backend.count(), 10);

        // Sequenced dispatch also respects session mute.
        let fence = NotificationOrderFence::default();
        let seq_muted = service.dispatch_sequenced(&request, &fence, fence.next_seq());
        assert!(seq_muted.muted);
        assert_eq!(backend.count(), 10);

        // Unrelated session is unaffected.
        let other = service.dispatch_with_chatty_at(&targeted_request("ws-1", "s2"), 1_032);
        assert!(other.submitted);
        assert_eq!(backend.count(), 11);

        // Unmuting restores delivery.
        service.mute_session_notifications("s1", false);
        assert!(!service.is_session_muted("s1"));
        let resumed = service.dispatch_with_chatty_at(&request, 1_033);
        assert!(resumed.submitted);
        assert_eq!(backend.count(), 12);
    }

    #[test]
    fn chatty_tracker_prunes_alerts_outside_rolling_window() {
        let tracker = ChattyTracker::default();
        for i in 0..9 {
            assert!(tracker.record_alert("s1", i).is_none());
        }
        assert_eq!(tracker.alert_count("s1", 59), 9);
        // Once 60s have passed since the earliest alert, older entries expire.
        assert!(tracker.record_alert("s1", CHATTY_WINDOW_SECS + 5).is_none());
        assert_eq!(tracker.alert_count("s1", CHATTY_WINDOW_SECS + 5), 4);
    }

    #[test]
    fn fenced_backend_effects_run_inside_the_delivery_critical_section() {
        // A withdrawal that settled its watermark and only then closed the pane let a newer
        // dispatch show in between, and the late close deleted that newer banner. Each backend
        // effect must run while another thread cannot enter the fence.
        struct ProbeBackend {
            fence: Arc<NotificationOrderFence>,
            key: TargetKey,
            effects_held_out: Arc<std::sync::Mutex<Vec<bool>>>,
        }
        impl ProbeBackend {
            fn record_whether_other_threads_are_held_out(&self) {
                let held_out = std::thread::scope(|scope| {
                    scope
                        .spawn(|| self.fence.delivery_lock(&self.key).try_lock().is_none())
                        .join()
                        .expect("probe thread")
                });
                self.effects_held_out
                    .lock()
                    .expect("probe lock")
                    .push(held_out);
            }
        }
        impl NativeNotificationBackend for ProbeBackend {
            fn submit(&self, _content: &NotificationContent) -> Result<(), String> {
                self.record_whether_other_threads_are_held_out();
                Ok(())
            }
            fn withdraw(&self, _target: &NotificationTarget) -> Result<(), String> {
                self.record_whether_other_threads_are_held_out();
                Ok(())
            }
        }

        let fence = Arc::new(NotificationOrderFence::default());
        let effects_held_out = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = NotificationService::new(
            Box::new(FakePermissionProvider::new(macos_status(
                NotificationAuthorization::Authorized,
            ))),
            Box::new(ProbeBackend {
                fence: Arc::clone(&fence),
                key: target_key(&target_of("ws-1", "fe-1")),
                effects_held_out: Arc::clone(&effects_held_out),
            }),
        );
        let target = target_of("ws-1", "fe-1");

        let withdraw_seq = fence.next_seq();
        let dispatch_seq = fence.next_seq();
        assert_eq!(
            service.withdraw_sequenced(&target, &fence, withdraw_seq),
            Ok(())
        );
        assert!(
            service
                .dispatch_sequenced(&targeted_request("ws-1", "fe-1"), &fence, dispatch_seq)
                .submitted
        );

        assert_eq!(
            *effects_held_out.lock().expect("probe lock"),
            vec![true, true],
            "the withdrawal's close and the dispatch's show both ran under the delivery lock"
        );
    }

    // -----------------------------------------------------------------------
    // TLA+ trace export (specs/NotificationDeliveryTrace.tla)
    // -----------------------------------------------------------------------

    /// Fake OS notification centre shared by every service in one trace.
    #[derive(Default)]
    struct TraceOs {
        visible: std::sync::Mutex<HashMap<String, usize>>,
        withdraw_calls: AtomicUsize,
    }

    impl TraceOs {
        fn visible(&self, pane: &str) -> usize {
            self.visible
                .lock()
                .expect("os lock")
                .get(pane)
                .copied()
                .unwrap_or(0)
        }
    }

    #[derive(Default)]
    struct TraceRecorder {
        events: std::sync::Mutex<Vec<serde_json::Value>>,
    }

    impl TraceRecorder {
        fn push(&self, event: serde_json::Value) {
            self.events.lock().expect("recorder lock").push(event);
        }

        fn events(&self) -> Vec<serde_json::Value> {
            self.events.lock().expect("recorder lock").clone()
        }
    }

    /// A withdrawal the backend settles re-entrantly between the fence claim and its banner
    /// registration: the Linux `submit_fenced` window.
    struct TraceRace {
        fence: Arc<NotificationOrderFence>,
        recorder: Arc<TraceRecorder>,
        pane: String,
        dispatch_seq: u64,
        withdraw_seq: u64,
    }

    struct TraceBackend {
        os: Arc<TraceOs>,
        race: Option<TraceRace>,
    }

    impl NativeNotificationBackend for TraceBackend {
        fn submit(&self, content: &NotificationContent) -> Result<(), String> {
            let pane = content
                .target
                .as_ref()
                .map(|target| target.session_id.clone())
                .unwrap_or_default();
            *self
                .os
                .visible
                .lock()
                .expect("os lock")
                .entry(pane)
                .or_default() += 1;
            Ok(())
        }

        fn submit_fenced(
            &self,
            content: &NotificationContent,
            superseded: &(dyn Fn() -> bool + Send + Sync),
        ) -> Result<(), String> {
            if let Some(race) = &self.race {
                race.recorder.push(serde_json::json!({
                    "event": "dispatch_claim", "pane": race.pane, "seq": race.dispatch_seq,
                }));
                trace_withdraw(
                    &trace_service(Arc::clone(&self.os), None),
                    &race.fence,
                    &race.recorder,
                    &self.os,
                    &race.pane,
                    race.withdraw_seq,
                );
            }
            show_unless_superseded((), superseded, drop, || self.submit(content)).map(drop)
        }

        fn withdraw(&self, target: &NotificationTarget) -> Result<(), String> {
            self.os.withdraw_calls.fetch_add(1, Ordering::SeqCst);
            self.os
                .visible
                .lock()
                .expect("os lock")
                .insert(target.session_id.clone(), 0);
            Ok(())
        }
    }

    fn trace_service(os: Arc<TraceOs>, race: Option<TraceRace>) -> NotificationService {
        NotificationService::new(
            Box::new(FakePermissionProvider::new(macos_status(
                NotificationAuthorization::Authorized,
            ))),
            Box::new(TraceBackend { os, race }),
        )
    }

    fn trace_alloc(
        fence: &NotificationOrderFence,
        recorder: &TraceRecorder,
        kind: &str,
        pane: &str,
    ) -> u64 {
        let seq = fence.next_seq();
        recorder.push(serde_json::json!({
            "event": "alloc", "kind": kind, "pane": pane, "seq": seq,
        }));
        seq
    }

    fn trace_dispatch(
        service: &NotificationService,
        fence: &NotificationOrderFence,
        recorder: &TraceRecorder,
        os: &TraceOs,
        pane: &str,
        seq: u64,
    ) -> DispatchNotificationResult {
        let before = os.visible(pane);
        let result = service.dispatch_sequenced(&targeted_request("ws", pane), fence, seq);
        let after = os.visible(pane);
        recorder.push(serde_json::json!({
            "event": "dispatch_done", "pane": pane, "seq": seq,
            "submitted": result.submitted, "shown": after > before, "visible": after,
        }));
        result
    }

    fn trace_withdraw(
        service: &NotificationService,
        fence: &NotificationOrderFence,
        recorder: &TraceRecorder,
        os: &TraceOs,
        pane: &str,
        seq: u64,
    ) {
        let calls_before = os.withdraw_calls.load(Ordering::SeqCst);
        service
            .withdraw_sequenced(&target_of("ws", pane), fence, seq)
            .expect("trace withdrawal");
        let applied = os.withdraw_calls.load(Ordering::SeqCst) > calls_before;
        recorder.push(serde_json::json!({
            "event": "withdraw_done", "pane": pane, "seq": seq,
            "applied": applied, "visible": os.visible(pane),
        }));
    }

    fn write_trace(name: &str, events: &[serde_json::Value]) -> std::path::PathBuf {
        let dir = std::env::var_os("FERRYX_TRACE_OUT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("ferryx-notification-traces"));
        std::fs::create_dir_all(&dir).expect("create trace output dir");
        let mut body = String::new();
        for (index, event) in events.iter().enumerate() {
            let mut line = event.clone();
            line.as_object_mut()
                .expect("trace events are objects")
                .insert("step".into(), serde_json::json!(index + 1));
            body.push_str(&line.to_string());
            body.push('\n');
        }
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write ndjson trace");
        path
    }

    fn mutate_trace(
        events: &[serde_json::Value],
        event: &str,
        seq: u64,
        field: &str,
        value: serde_json::Value,
    ) -> Vec<serde_json::Value> {
        let mut mutated = events.to_vec();
        let line = mutated
            .iter_mut()
            .find(|line| line["event"] == event && line["seq"] == seq)
            .expect("event to mutate");
        line[field] = value;
        mutated
    }

    #[test]
    fn trace_export_notification_fence() {
        let os = Arc::new(TraceOs::default());
        let recorder = Arc::new(TraceRecorder::default());
        let fence = Arc::new(NotificationOrderFence::default());
        let service = trace_service(Arc::clone(&os), None);

        // p1: dispatch, recall, newer dispatch stamped in that order; the blocking threads finish
        // newest first, then the recall, then the oldest dispatch.
        let stale_dispatch = trace_alloc(&fence, &recorder, "dispatch", "p1");
        let stale_withdraw = trace_alloc(&fence, &recorder, "withdraw", "p1");
        let newest = trace_alloc(&fence, &recorder, "dispatch", "p1");
        assert!(trace_dispatch(&service, &fence, &recorder, &os, "p1", newest).submitted);
        trace_withdraw(&service, &fence, &recorder, &os, "p1", stale_withdraw);
        assert_eq!(
            trace_dispatch(&service, &fence, &recorder, &os, "p1", stale_dispatch),
            DispatchNotificationResult::suppressed()
        );
        assert_eq!(
            os.visible("p1"),
            1,
            "the newest banner survives the stale recall"
        );
        let recall = trace_alloc(&fence, &recorder, "withdraw", "p1");
        trace_withdraw(&service, &fence, &recorder, &os, "p1", recall);
        assert_eq!(os.visible("p1"), 0);

        // p2: the recall settles before the dispatch it supersedes starts.
        let early_dispatch = trace_alloc(&fence, &recorder, "dispatch", "p2");
        let early_withdraw = trace_alloc(&fence, &recorder, "withdraw", "p2");
        trace_withdraw(&service, &fence, &recorder, &os, "p2", early_withdraw);
        assert!(!trace_dispatch(&service, &fence, &recorder, &os, "p2", early_dispatch).submitted);

        // p2: a recall lands between the claim and the banner registration.
        let raced_dispatch = trace_alloc(&fence, &recorder, "dispatch", "p2");
        let raced_withdraw = trace_alloc(&fence, &recorder, "withdraw", "p2");
        let racing = trace_service(
            Arc::clone(&os),
            Some(TraceRace {
                fence: Arc::clone(&fence),
                recorder: Arc::clone(&recorder),
                pane: "p2".into(),
                dispatch_seq: raced_dispatch,
                withdraw_seq: raced_withdraw,
            }),
        );
        assert!(trace_dispatch(&racing, &fence, &recorder, &os, "p2", raced_dispatch).submitted);
        assert_eq!(os.visible("p2"), 0, "the raced banner was never shown");

        // A fresh prompt after all of that still shows.
        let fresh = trace_alloc(&fence, &recorder, "dispatch", "p1");
        assert!(trace_dispatch(&service, &fence, &recorder, &os, "p1", fresh).submitted);
        assert_eq!(os.visible("p1"), 1);

        let events = recorder.events();
        write_trace("notification_fence.valid.ndjson", &events);
        // Mutations TLC must reject: the stale dispatch resurrecting its banner, and an applied
        // recall that left the banner on screen.
        let resurrected = mutate_trace(
            &events,
            "dispatch_done",
            stale_dispatch,
            "submitted",
            serde_json::json!(true),
        );
        let resurrected = mutate_trace(
            &resurrected,
            "dispatch_done",
            stale_dispatch,
            "shown",
            serde_json::json!(true),
        );
        write_trace(
            "notification_fence.negative_resurrected_dispatch.ndjson",
            &mutate_trace(
                &resurrected,
                "dispatch_done",
                stale_dispatch,
                "visible",
                serde_json::json!(2),
            ),
        );
        write_trace(
            "notification_fence.negative_dropped_withdraw.ndjson",
            &mutate_trace(
                &events,
                "withdraw_done",
                recall,
                "visible",
                serde_json::json!(1),
            ),
        );
        // A fresh prompt that never showed, one reported as refused, and a wrong banner count.
        let hidden = mutate_trace(
            &events,
            "dispatch_done",
            fresh,
            "shown",
            serde_json::json!(false),
        );
        write_trace(
            "notification_fence.negative_hidden_dispatch.ndjson",
            &mutate_trace(
                &hidden,
                "dispatch_done",
                fresh,
                "visible",
                serde_json::json!(0),
            ),
        );
        write_trace(
            "notification_fence.negative_refused_dispatch.ndjson",
            &mutate_trace(
                &events,
                "dispatch_done",
                fresh,
                "submitted",
                serde_json::json!(false),
            ),
        );
        write_trace(
            "notification_fence.negative_extra_banner.ndjson",
            &mutate_trace(
                &events,
                "dispatch_done",
                fresh,
                "visible",
                serde_json::json!(2),
            ),
        );
        // A due recall the fence ignored, so the banner stayed.
        let ignored = mutate_trace(
            &events,
            "withdraw_done",
            recall,
            "applied",
            serde_json::json!(false),
        );
        write_trace(
            "notification_fence.negative_ignored_recall.ndjson",
            &mutate_trace(
                &ignored,
                "withdraw_done",
                recall,
                "visible",
                serde_json::json!(1),
            ),
        );
    }
}
