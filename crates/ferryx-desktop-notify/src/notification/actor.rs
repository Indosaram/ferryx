//! Single-authority `DesktopNotificationActor` owning `ferryx_notify::AttentionKernel`.
//!
//! All desktop attention state, settle/snooze timers, OS banner submission and
//! withdrawal, Dock/Tray badge updates, audio playback, settings persistence,
//! diagnostics snapshots, and daemon presence synchronization flow through this
//! actor.

use super::activation::{NotificationActivation, NotificationActivations};
use super::audio::NotificationAudioPlayer;
use super::macos_dock;
use super::model::{
    sanitize_text, truncate_text, NotificationContent, NotificationPlatform,
    NotificationProbeOutcome, NotificationProbeResult, NotificationSound, PlaySoundResult,
    MAX_BODY_LEN, MAX_TITLE_LEN,
};
use super::permission::{self, query_fresh_permission_status};
use super::settings_store;
use ferryx_agent_control_proto::{AgentControlOp, AgentControlState};
use ferryx_daemon_client::daemon::client::{DaemonClient, RegisteredLifecycle};
use ferryx_daemon_client::daemon::protocol::{
    AgentAttentionDeltaPayload, AgentOutcome, DaemonRemoteEvent, DaemonRequest, DaemonResponse,
    DesktopPresenceUpdate,
};
use ferryx_foundation::blocking::run_blocking;
use ferryx_hub_proto::supervisor::panel_contract::SessionRef;
use ferryx_notify::{
    AttentionAction, AttentionInput, AttentionKey, AttentionKind, AttentionSnapshot,
    AttentionStatus, BannerContent, DiagnosticEvent, InitialTriage, KernelEffect, NavigationTarget,
    NotificationDiagnostics, NotificationSettings, PromptAction, SystemNoticeKind,
};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::{mpsc, oneshot, Notify};

pub const ATTENTION_SNAPSHOT_UPDATED_EVENT: &str = "attention_snapshot_updated";
pub const NOTIFICATION_SETTINGS_CHANGED_EVENT: &str = "notification_settings_changed";

/// Daemon event carrying supervisor panel updates (matching `daemon/server/panel_events.rs`).
const SUPERVISOR_PANEL_EVENT: &str = "supervisor_panel_event";

/// Seam connecting click-activation navigation to the desktop app's `WindowRegistry` and
/// `AttentionNavigationQueue`.
pub trait NotificationWindowRouter<R: Runtime>: Send + Sync + 'static {
    fn dispatch_attention_navigation(
        &self,
        app: &AppHandle<R>,
        target: NavigationTarget,
        pane_session_id: Option<&str>,
    ) -> Option<String>;

    /// Every pane session id some desktop window owns or views.
    fn list_session_ids(&self, app: &AppHandle<R>) -> Vec<String>;
}

/// No-op window router used when no desktop window registry is wired.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopNotificationWindowRouter;

impl<R: Runtime> NotificationWindowRouter<R> for NoopNotificationWindowRouter {
    fn dispatch_attention_navigation(
        &self,
        _app: &AppHandle<R>,
        _target: NavigationTarget,
        _pane_session_id: Option<&str>,
    ) -> Option<String> {
        None
    }

    fn list_session_ids(&self, _app: &AppHandle<R>) -> Vec<String> {
        Vec::new()
    }
}

/// Seam connecting desktop attention clear/ack events to the embedded remote gateway's push
/// withdrawal path (`RemoteGatewayState::acknowledge_push`).
pub trait RemotePresenceHook<R: Runtime>: Send + Sync + 'static {
    fn acknowledge_mobile_push(&self, app: &AppHandle<R>, session_ref: String);
}

/// No-op remote presence hook used when no embedded remote gateway is wired.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopRemotePresenceHook;

impl<R: Runtime> RemotePresenceHook<R> for NoopRemotePresenceHook {
    fn acknowledge_mobile_push(&self, _app: &AppHandle<R>, _session_ref: String) {}
}

/// Metadata cached from daemon `agent_attention_delta` / `panel.session` so
/// subsequent `terminal_bell` or `desktop_notification` events carry labels.
#[derive(Debug, Clone, Default)]
struct CachedSessionMeta {
    agent: Option<String>,
    workspace_id: Option<String>,
    title: Option<String>,
    /// The paired host that runs this session reports its state here itself.
    reported_by_owner: bool,
    /// Session is currently owned by the supervisor (suppress owner alerts).
    supervisor_owned: bool,
}

/// Maximum queued events held per paired proxy while its owner lookup is in flight.
const MAX_PENDING_PAIRED_EVENTS: usize = 64;

/// How long an alert waits for the daemon to name the session behind a paired pane's proxy id.
const PAIRED_OWNER_TIMEOUT: Duration = Duration::from_secs(2);

/// How long after a lookup the daemon did not answer the next one starts.
const PAIRED_OWNER_RETRY: Duration = Duration::from_secs(30);

/// Trailing coalescing window for writing `notification-diagnostics.json` on event bursts.
/// Explicit `GetDiagnostics` calls and actor shutdown flush immediately without waiting.
const DIAGNOSTICS_WRITE_DEBOUNCE: Duration = Duration::from_secs(2);

/// The session a paired pane's proxy id (`daemon-session:<hash>`) stands for, as the machine that
/// runs it names it. The UI and the paired host's own reports use this id, never the proxy's.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PairedOwner {
    host_id: String,
    session_id: String,
}

impl From<&ferryx_terminal_runtime::paired_daemon::Descriptor> for PairedOwner {
    fn from(descriptor: &ferryx_terminal_runtime::paired_daemon::Descriptor) -> Self {
        Self {
            host_id: descriptor.host_id.clone(),
            session_id: descriptor.target.session_id.clone(),
        }
    }
}

/// What the daemon said about a proxy id.
#[derive(Debug)]
enum OwnerLookup {
    Found(PairedOwner),
    Unknown,
    /// It timed out or could not be reached, so the lookup is made again later.
    Unanswered,
}

/// What a task the actor started brings back to it.
#[derive(Debug)]
enum PairedAnswer {
    Owner(String, OwnerLookup),
    /// The owners the banner click of this number waited for have all been answered before this.
    Clicked(u64, NavigationTarget),
}

/// What a lookup's answer settles.
#[derive(Debug)]
struct SettledOwner {
    /// The events that waited for it.
    held: Vec<DaemonRemoteEvent>,
    /// Who to file them under, when known.
    owner: Option<PairedOwner>,
    /// A retry has to be started; until it answers, alerts are filed under the proxy id.
    retry: bool,
}

/// What to do with a daemon event.
#[derive(Debug)]
enum RoutedEvent {
    /// File it now, under the owner's session when one is named.
    File(DaemonRemoteEvent, Option<PairedOwner>),
    /// It is held. When a proxy id is named, its lookup has to be started.
    Held(Option<String>),
}

/// The owners behind the paired panes' proxy ids, and the events held until one is named.
#[derive(Debug, Default)]
struct PairedOwners {
    /// Newest last. A proxy id is a hash of its target, daemon epoch included, so an answer stays
    /// true, and one session has several proxies after a reattach under a new epoch.
    known: Vec<(String, PairedOwner)>,
    /// Events of each proxy id being looked up, in arrival order.
    held: HashMap<String, Vec<DaemonRemoteEvent>>,
    /// Proxy ids whose lookup went unanswered and is being retried.
    retrying: HashSet<String>,
    /// When each paired session (`<host>:<session>`) was last on screen in front of the user.
    seen_at_ms: HashMap<String, u64>,
}

impl PairedOwners {
    fn known_owner(&self, proxy_id: &str) -> Option<&PairedOwner> {
        self.known
            .iter()
            .find(|(id, _)| id == proxy_id)
            .map(|(_, owner)| owner)
    }

    fn route(&mut self, event: DaemonRemoteEvent, can_look_up: bool) -> RoutedEvent {
        let proxy_id = event
            .payload
            .get("sessionId")
            .and_then(|v| v.as_str())
            .filter(|id| ferryx_terminal_runtime::paired_runtime::Runtime::owns(id))
            .map(str::to_string);
        let Some(proxy_id) = proxy_id else {
            return RoutedEvent::File(event, None);
        };
        if let Some(owner) = self.known_owner(&proxy_id) {
            return RoutedEvent::File(event, Some(owner.clone()));
        }
        if let Some(held) = self.held.get_mut(&proxy_id) {
            if held.len() < MAX_PENDING_PAIRED_EVENTS {
                held.push(event);
            }
            return RoutedEvent::Held(None);
        }
        if !can_look_up || self.retrying.contains(&proxy_id) {
            return RoutedEvent::File(event, None);
        }
        self.held.insert(proxy_id.clone(), vec![event]);
        RoutedEvent::Held(Some(proxy_id))
    }

    /// Whether to look up the owner of a pane a window shows. Its events wait for the answer.
    fn begin_lookup(&mut self, proxy_id: &str) -> bool {
        if self.known_owner(proxy_id).is_some()
            || self.retrying.contains(proxy_id)
            || self.held.contains_key(proxy_id)
        {
            return false;
        }
        self.held.insert(proxy_id.to_string(), Vec::new());
        true
    }

    /// Takes a lookup's answer. A click and an event may look the same proxy id up at once.
    fn settle(&mut self, proxy_id: &str, lookup: OwnerLookup) -> SettledOwner {
        let mut retry = false;
        match lookup {
            OwnerLookup::Found(owner) => {
                self.retrying.remove(proxy_id);
                if self.known_owner(proxy_id).is_none() {
                    self.known.push((proxy_id.to_string(), owner));
                }
            }
            OwnerLookup::Unknown => {
                self.retrying.remove(proxy_id);
            }
            OwnerLookup::Unanswered => {
                retry = self.known_owner(proxy_id).is_none()
                    && self.retrying.insert(proxy_id.to_string());
            }
        }
        SettledOwner {
            held: self.held.remove(proxy_id).unwrap_or_default(),
            owner: self.known_owner(proxy_id).cloned(),
            retry,
        }
    }

    /// Notes the session in front of the user, by the id its owner has for it.
    fn note_seen(&mut self, session_ref: Option<String>, now_ms: u64) {
        if let Some(session_ref) = session_ref.filter(|id| !id.starts_with("local:")) {
            self.seen_at_ms.insert(session_ref, now_ms);
        }
    }

    /// The proxy id a window owns the pane of `target` by, when a paired host runs it.
    fn proxy_id_of(
        &self,
        target: &NavigationTarget,
        owned_by_window: impl Fn(&str) -> bool,
    ) -> Option<&str> {
        let (host_id, session_id) = session_of_target(target)?;
        self.known
            .iter()
            .rev()
            .filter(|(_, owner)| owner.host_id == host_id && owner.session_id == session_id)
            .map(|(proxy_id, _)| proxy_id.as_str())
            .find(|proxy_id| owned_by_window(proxy_id))
    }

    /// Those of the sessions windows own (`owned`) that may be the one of `target`: a paired host
    /// runs it, no window is known to have it, and these proxy ids have no known owner yet.
    fn unknown_panes_for(&self, target: &NavigationTarget, mut owned: Vec<String>) -> Vec<String> {
        let has_window = |session_id: &str| owned.iter().any(|id| id == session_id);
        let Some((host_id, session_id)) = session_of_target(target) else {
            return Vec::new();
        };
        if host_id == "local"
            || has_window(&session_id)
            || self.proxy_id_of(target, has_window).is_some()
        {
            return Vec::new();
        }
        owned.retain(|id| {
            ferryx_terminal_runtime::paired_runtime::Runtime::owns(id)
                && self.known_owner(id).is_none()
        });
        owned
    }
}

/// The host and session a click on `target` opens.
fn session_of_target(target: &NavigationTarget) -> Option<(String, String)> {
    match target {
        NavigationTarget::Session {
            host_id,
            backend_session_id,
            ..
        } => Some((normalize_host_id(host_id), backend_session_id.clone())),
        NavigationTarget::SupervisorDecision { session_ref, .. } => {
            let parsed = SessionRef::parse(session_ref).ok()?;
            Some((
                normalize_host_id(parsed.host_id()),
                parsed.backend_session_id().to_string(),
            ))
        }
        NavigationTarget::Mail { .. }
        | NavigationTarget::BrowserApproval { .. }
        | NavigationTarget::SupervisorChat { .. } => None,
    }
}

/// Sanitized alert summary for a pending browser automation approval.
#[derive(Debug, Clone)]
pub struct BrowserApprovalAlert {
    pub id: String,
    pub title: String,
    pub body: String,
}

enum ActorCmd {
    GetSnapshot(oneshot::Sender<AttentionSnapshot>),
    GetSettings(oneshot::Sender<NotificationSettings>),
    SetSettings {
        settings: NotificationSettings,
        reply: oneshot::Sender<Result<NotificationSettings, String>>,
    },
    GetDiagnostics(oneshot::Sender<NotificationDiagnostics>),
    ApplyInput {
        input: AttentionInput,
        reply: Option<oneshot::Sender<()>>,
    },
    SubmitMailAlert {
        account_id: String,
        email_id: String,
        episode_id: String,
        re_alert: bool,
        title: String,
        body: String,
        sound: Option<NotificationSound>,
    },
    SubmitSystemNoticeChecked {
        kind: SystemNoticeKind,
        id: String,
        title: String,
        body: String,
        target: Option<NavigationTarget>,
        reply: oneshot::Sender<bool>,
    },
    SyncBrowserApprovals(Vec<BrowserApprovalAlert>),
    HandleOsClick(NotificationActivation),
    /// A window shows this paired pane; its owner, when the caller knows it.
    PairedPaneShown(String, Option<PairedOwner>),
    IngestRemoteEvent(DaemonRemoteEvent),
    IngestPanelFallback(serde_json::Value),
    ResyncPresence {
        reply: Option<oneshot::Sender<bool>>,
    },
    PermissionSummaryRefreshed(String),
    ProbeDelivery {
        send_test: bool,
        sound: NotificationSound,
        reply: oneshot::Sender<NotificationProbeResult>,
    },
    ProbeCompleted {
        permission_summary: String,
        event: Option<DiagnosticEvent>,
    },
}

enum BannerOp {
    Show {
        content: NotificationContent,
        skip_permission_preflight: bool,
    },
    Withdraw(String),
}

/// Thread-safe handle to the running desktop notification actor.
#[derive(Clone)]
pub struct DesktopNotificationActor {
    tx: mpsc::UnboundedSender<ActorCmd>,
    audio: Arc<NotificationAudioPlayer>,
}

impl DesktopNotificationActor {
    pub fn start<R: Runtime>(
        app: AppHandle<R>,
        daemon_client: Option<Arc<DaemonClient<RegisteredLifecycle>>>,
        activations: Arc<NotificationActivations>,
    ) -> Self {
        Self::start_with_paths(
            app,
            daemon_client,
            activations,
            settings_store::settings_path(),
            settings_store::diagnostics_path(),
        )
    }

    pub fn start_with_paths<R: Runtime>(
        app: AppHandle<R>,
        daemon_client: Option<Arc<DaemonClient<RegisteredLifecycle>>>,
        activations: Arc<NotificationActivations>,
        settings_path: Option<PathBuf>,
        diagnostics_path: Option<PathBuf>,
    ) -> Self {
        Self::start_with_hooks(
            app,
            daemon_client,
            activations,
            settings_path,
            diagnostics_path,
            Arc::new(NoopNotificationWindowRouter),
            Arc::new(NoopRemotePresenceHook),
        )
    }

    pub fn start_with_hooks<R, W, P>(
        app: AppHandle<R>,
        daemon_client: Option<Arc<DaemonClient<RegisteredLifecycle>>>,
        activations: Arc<NotificationActivations>,
        settings_path: Option<PathBuf>,
        diagnostics_path: Option<PathBuf>,
        window_router: Arc<W>,
        remote_presence: Arc<P>,
    ) -> Self
    where
        R: Runtime,
        W: NotificationWindowRouter<R>,
        P: RemotePresenceHook<R>,
    {
        let initial_settings = settings_path
            .as_deref()
            .and_then(|p| settings_store::load_settings_from_path(p).ok())
            .unwrap_or_default();

        let (tx, rx) = mpsc::unbounded_channel();
        let self_weak_tx = tx.downgrade();
        let audio = Arc::new(NotificationAudioPlayer::new());
        let audio_for_loop = Arc::clone(&audio);

        let bundle_or_aumid = resolve_bundle_or_aumid(&app);
        let app_id = app.config().identifier.clone();

        let spawn_actor = move || {
            tauri::async_runtime::spawn(run_actor_loop(
                rx,
                self_weak_tx,
                app,
                daemon_client,
                activations,
                audio_for_loop,
                initial_settings,
                settings_path,
                diagnostics_path,
                bundle_or_aumid,
                app_id,
                window_router,
                remote_presence,
            ));
        };
        spawn_actor();

        Self { tx, audio }
    }

    pub async fn get_snapshot(&self) -> AttentionSnapshot {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(ActorCmd::GetSnapshot(reply));
        rx.await.unwrap_or_default()
    }

    pub async fn get_settings(&self) -> NotificationSettings {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(ActorCmd::GetSettings(reply));
        rx.await.unwrap_or_default()
    }

    pub async fn set_settings(
        &self,
        settings: NotificationSettings,
    ) -> Result<NotificationSettings, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ActorCmd::SetSettings { settings, reply })
            .map_err(|_| "notification actor unavailable".to_string())?;
        rx.await
            .map_err(|_| "notification actor dropped settings reply".to_string())?
    }

    pub async fn get_diagnostics(&self) -> NotificationDiagnostics {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(ActorCmd::GetDiagnostics(reply));
        rx.await.unwrap_or_default()
    }

    pub async fn observe(
        &self,
        window_label: String,
        activity_mode: String,
        active_session_ref: Option<String>,
        interacted_at_ms: Option<u64>,
    ) {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(ActorCmd::ApplyInput {
            input: AttentionInput::Observe {
                window_label,
                activity_mode,
                active_session_ref,
                interacted_at_ms,
            },
            reply: Some(reply),
        });
        let _ = rx.await;
    }

    pub fn observe_window_focus(&self, window_label: &str, focused: bool) {
        let _ = self.tx.send(ActorCmd::ApplyInput {
            input: AttentionInput::WindowFocus {
                window_label: window_label.to_string(),
                focused,
            },
            reply: None,
        });
    }

    pub fn observe_window_closed(&self, window_label: &str) {
        let _ = self.tx.send(ActorCmd::ApplyInput {
            input: AttentionInput::WindowClosed {
                window_label: window_label.to_string(),
            },
            reply: None,
        });
    }

    pub async fn dispatch_action(&self, action: AttentionAction) {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(ActorCmd::ApplyInput {
            input: AttentionInput::Action(action),
            reply: Some(reply),
        });
        let _ = rx.await;
    }

    pub async fn submit_input(&self, input: AttentionInput) {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(ActorCmd::ApplyInput {
            input,
            reply: Some(reply),
        });
        let _ = rx.await;
    }

    pub async fn submit_mail_alert(
        &self,
        account_id: String,
        email_id: String,
        title: String,
        body: String,
        sound: Option<NotificationSound>,
    ) {
        let _ = self.tx.send(ActorCmd::SubmitMailAlert {
            account_id,
            episode_id: email_id.clone(),
            email_id,
            re_alert: false,
            title,
            body,
            sound,
        });
    }

    pub async fn submit_mail_reminder(
        &self,
        account_id: String,
        email_id: String,
        reminder_id: String,
        title: String,
        body: String,
        sound: Option<NotificationSound>,
    ) {
        let _ = self.tx.send(ActorCmd::SubmitMailAlert {
            account_id,
            email_id,
            episode_id: reminder_id,
            re_alert: true,
            title,
            body,
            sound,
        });
    }

    /// Configures a deterministic audio sink opener and retry cooldown for integration tests
    /// running on headless CI hosts without OS audio hardware.
    #[doc(hidden)]
    pub fn set_test_audio_hook(
        &self,
        opener: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
        retry_cooldown: Duration,
    ) {
        self.audio.set_test_hook(opener, retry_cooldown, None, None);
    }

    pub fn submit_browser_page(
        &self,
        origin: String,
        tag: Option<String>,
        title: String,
        body: String,
    ) {
        let _ = self.tx.send(ActorCmd::ApplyInput {
            input: AttentionInput::LocalSubmit {
                key: AttentionKey::BrowserPage { origin, tag },
                kind: AttentionKind::System,
                title,
                body,
                episode_id: None,
                target: None,
            },
            reply: None,
        });
    }

    pub fn sync_browser_approvals(&self, pending: &[BrowserApprovalAlert]) {
        let _ = self
            .tx
            .send(ActorCmd::SyncBrowserApprovals(pending.to_vec()));
    }

    pub fn submit_system_notice(
        &self,
        kind: SystemNoticeKind,
        id: String,
        title: String,
        body: String,
        target: Option<NavigationTarget>,
    ) {
        let _ = self.tx.send(ActorCmd::ApplyInput {
            input: AttentionInput::LocalSubmit {
                key: AttentionKey::System { kind, id },
                kind: kind.attention_kind(),
                title,
                body,
                episode_id: None,
                target,
            },
            reply: None,
        });
    }

    /// Submits a system notice and resolves to `true` only when the actor accepted
    /// and emitted a desktop banner (returning `false` when disabled, privacy-silenced,
    /// or otherwise suppressed).
    pub async fn submit_system_notice_checked(
        &self,
        kind: SystemNoticeKind,
        id: String,
        title: String,
        body: String,
        target: Option<NavigationTarget>,
    ) -> bool {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(ActorCmd::SubmitSystemNoticeChecked {
                kind,
                id,
                title,
                body,
                target,
                reply,
            })
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Withdraws a previously submitted system notice (e.g. when a remote microphone guest stops talking).
    pub fn remove_system_notice(&self, kind: SystemNoticeKind, id: String) {
        let _ = self.tx.send(ActorCmd::ApplyInput {
            input: AttentionInput::RemoveItem {
                key: AttentionKey::System { kind, id },
            },
            reply: None,
        });
    }

    pub fn handle_os_click(&self, activation: impl Into<NotificationActivation>) {
        let _ = self.tx.send(ActorCmd::HandleOsClick(activation.into()));
    }

    /// Tells that a window shows the pane of `proxy_id`: its owner is asked for now, so that a
    /// banner click finds the window without the daemon.
    pub fn paired_pane_shown(&self, proxy_id: &str) {
        let _ = self
            .tx
            .send(ActorCmd::PairedPaneShown(proxy_id.to_string(), None));
    }

    /// Tells whose session the pane of `proxy_id` is, as the daemon described it at the attach.
    pub fn learn_paired_owner(
        &self,
        proxy_id: &str,
        descriptor: &ferryx_terminal_runtime::paired_daemon::Descriptor,
    ) {
        let _ = self.tx.send(ActorCmd::PairedPaneShown(
            proxy_id.to_string(),
            Some(descriptor.into()),
        ));
    }

    pub fn ingest_remote_event(&self, event: DaemonRemoteEvent) {
        let _ = self.tx.send(ActorCmd::IngestRemoteEvent(event));
    }

    pub fn ingest_panel_fallback(&self, panel: serde_json::Value) {
        let _ = self.tx.send(ActorCmd::IngestPanelFallback(panel));
    }

    /// Re-sends the latest `DesktopPresenceUpdate` to the daemon immediately (e.g. on reconnect).
    /// Returns `true` when the daemon confirmed native `UpdateDesktopPresenceOk`.
    pub async fn resync_presence(&self) -> bool {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(ActorCmd::ResyncPresence { reply: Some(reply) })
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    pub async fn probe_delivery(
        &self,
        send_test: bool,
        sound: NotificationSound,
    ) -> NotificationProbeResult {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(ActorCmd::ProbeDelivery {
            send_test,
            sound,
            reply,
        });
        rx.await.unwrap_or_else(|_| NotificationProbeResult {
            outcome: NotificationProbeOutcome::Failed,
            status: NotificationPermissionStatusFallback::status(),
            test_submitted: false,
        })
    }

    pub async fn play_sound(
        &self,
        path: PathBuf,
        volume: Option<f32>,
        force: Option<bool>,
    ) -> PlaySoundResult {
        let audio = Arc::clone(&self.audio);
        let volume = volume.unwrap_or(100.0);
        let force = force.unwrap_or(false);
        run_blocking(move || Ok(audio.play(&path, volume, force)))
            .await
            .unwrap_or_else(|_| {
                PlaySoundResult::failed(super::model::PlaySoundReason::BackendError)
            })
    }
}

fn resolve_bundle_or_aumid<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let _ = app;
        ferryx_notify::permissions::current_bundle_identity().0
    }
    #[cfg(target_os = "windows")]
    {
        super::notify_rust_adapter::detect_windows_app_id(&app.config().identifier)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = app;
        Some("Ferryx".to_string())
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Wall-clock timestamp anchored to a monotonic [`Instant`] so backward NTP steps
/// never freeze settle/snooze timers or spin wakeups.
struct MonotonicWallClock {
    base_wall_ms: u64,
    base_instant: Instant,
}

impl MonotonicWallClock {
    fn new() -> Self {
        Self::from_anchor(unix_now_ms(), Instant::now())
    }

    fn from_anchor(base_wall_ms: u64, base_instant: Instant) -> Self {
        Self {
            base_wall_ms,
            base_instant,
        }
    }

    fn now_ms(&mut self) -> u64 {
        self.sample(unix_now_ms(), Instant::now())
    }

    fn sample(&mut self, wall_ms: u64, instant: Instant) -> u64 {
        let elapsed_ms = u64::try_from(
            instant
                .saturating_duration_since(self.base_instant)
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let mono = self.base_wall_ms.saturating_add(elapsed_ms);
        if wall_ms >= mono {
            self.base_wall_ms = wall_ms;
            self.base_instant = instant;
            wall_ms
        } else {
            mono
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_actor_loop<R, W, P>(
    mut rx: mpsc::UnboundedReceiver<ActorCmd>,
    self_weak_tx: mpsc::WeakUnboundedSender<ActorCmd>,
    app: AppHandle<R>,
    daemon_client: Option<Arc<DaemonClient<RegisteredLifecycle>>>,
    activations: Arc<NotificationActivations>,
    audio: Arc<NotificationAudioPlayer>,
    initial_settings: NotificationSettings,
    settings_path: Option<PathBuf>,
    diagnostics_path: Option<PathBuf>,
    bundle_or_aumid: Option<String>,
    app_id: String,
    window_router: Arc<W>,
    remote_presence: Arc<P>,
) where
    R: Runtime,
    W: NotificationWindowRouter<R>,
    P: RemotePresenceHook<R>,
{
    let mut clock = MonotonicWallClock::new();

    let mut kernel = ferryx_notify::AttentionKernel::new(initial_settings);
    let mut session_meta: HashMap<(String, String), CachedSessionMeta> = HashMap::new();
    let mut paired_owners = PairedOwners::default();
    let (owner_tx, mut owner_rx) = mpsc::unbounded_channel::<PairedAnswer>();
    // Counts banner clicks: one that waited for an owner gives way to a later one.
    let mut last_click = 0_u64;
    let mut active_browser_approvals: HashSet<String> = HashSet::new();
    let mut active_vault_approvals: HashSet<String> = HashSet::new();
    let mut next_deadline_ms: Option<u64> = None;

    let shutdown = tokio_util::sync::CancellationToken::new();
    let _shutdown_guard = shutdown.clone().drop_guard();

    // Sequential OS banner executor (preserves exact Show/Withdraw ordering).
    let (banner_tx, mut banner_rx) = mpsc::unbounded_channel::<BannerOp>();
    {
        let app_id = app_id.clone();
        let activations = Arc::clone(&activations);
        tauri::async_runtime::spawn(async move {
            while let Some(op) = banner_rx.recv().await {
                let app_id = app_id.clone();
                let activations = Arc::clone(&activations);
                let _ = run_blocking(move || {
                    match op {
                        BannerOp::Show {
                            content,
                            skip_permission_preflight,
                        } => {
                            let allowed = if skip_permission_preflight {
                                true
                            } else {
                                let status = permission::platform_permission_provider().status();
                                status.supported
                                    && !status.is_blocked()
                                    && !status.needs_permission_request()
                            };
                            if allowed {
                                if let Err(err) =
                                    submit_os_banner(&content, &app_id, Arc::clone(&activations))
                                {
                                    tracing::debug!(%err, "OS banner submission failed");
                                }
                            } else {
                                tracing::debug!("OS banner skipped by system permission preflight");
                            }
                        }
                        BannerOp::Withdraw(tag) => {
                            if let Err(err) = withdraw_os_banner(&tag, &app_id) {
                                tracing::debug!(%err, "OS banner withdrawal failed");
                            }
                        }
                    }
                    Ok(())
                })
                .await;
            }
        });
    }

    // Coalescing sequential Dock + Tray applier (retries transient failures).
    let badge_wanted = Arc::new(Mutex::new(None::<u32>));
    let badge_notify = Arc::new(Notify::new());
    {
        let app = app.clone();
        let wanted = Arc::clone(&badge_wanted);
        let notify = Arc::clone(&badge_notify);
        let cancel = shutdown.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = notify.notified() => {}
                }
                loop {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let next = wanted.lock().take();
                    let Some(count) = next else { break };
                    for attempt in 0..3 {
                        if cancel.is_cancelled() {
                            return;
                        }
                        let tray_app = app.clone();
                        let tray_res = run_blocking(move || {
                            crate::tray::apply_attention_count(&tray_app, count)
                                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
                        })
                        .await;
                        let dock_res = macos_dock::set_dock_badge_count(&app, count).await;
                        if tray_res.is_ok() && dock_res.is_ok() {
                            break;
                        }
                        if attempt < 2 {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => return,
                                _ = tokio::time::sleep(Duration::from_millis(75)) => {}
                            }
                        }
                    }
                }
            }
        });
    }

    // Coalescing diagnostics snapshot writer with trailing debounce on event bursts
    // and immediate flush on explicit GetDiagnostics or actor shutdown.
    let diag_pending = Arc::new(Mutex::new(None::<NotificationDiagnostics>));
    let diag_notify = Arc::new(Notify::new());
    let diag_flush = Arc::new(Notify::new());
    if let Some(path) = diagnostics_path {
        let pending = Arc::clone(&diag_pending);
        let notify = Arc::clone(&diag_notify);
        let flush = Arc::clone(&diag_flush);
        let cancel = shutdown.clone();
        tauri::async_runtime::spawn(async move {
            let persist_latest = |pending: &Arc<Mutex<Option<NotificationDiagnostics>>>,
                                  path: &PathBuf| {
                let next = pending.lock().take();
                let p = path.clone();
                async move {
                    let Some(diag) = next else { return };
                    let _ = run_blocking(move || {
                        if let Err(err) = settings_store::save_diagnostics_to_path(&p, &diag) {
                            tracing::debug!(%err, "failed to persist notification diagnostics");
                        }
                        Ok(())
                    })
                    .await;
                }
            };
            loop {
                let mut immediate = false;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        persist_latest(&pending, &path).await;
                        break;
                    }
                    _ = flush.notified() => {
                        immediate = true;
                    }
                    _ = notify.notified() => {}
                }
                if pending.lock().is_none() {
                    continue;
                }
                if !immediate {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            persist_latest(&pending, &path).await;
                            break;
                        }
                        _ = flush.notified() => {}
                        _ = tokio::time::sleep(DIAGNOSTICS_WRITE_DEBOUNCE) => {}
                    }
                }
                persist_latest(&pending, &path).await;
                if cancel.is_cancelled() {
                    persist_latest(&pending, &path).await;
                    break;
                }
            }
        });
    }

    // Coalescing presence syncer.
    type PendingPresence = (DesktopPresenceUpdate, Vec<oneshot::Sender<bool>>);
    let presence_pending = Arc::new(Mutex::new(None::<PendingPresence>));
    let presence_notify = Arc::new(Notify::new());
    let enqueue_presence = |update: DesktopPresenceUpdate, reply: Option<oneshot::Sender<bool>>| {
        if daemon_client.is_none() {
            if let Some(tx) = reply {
                let _ = tx.send(false);
            }
            return;
        }
        let mut guard = presence_pending.lock();
        let mut waiters = guard.take().map(|(_, w)| w).unwrap_or_default();
        if let Some(tx) = reply {
            waiters.push(tx);
        }
        *guard = Some((update, waiters));
        drop(guard);
        presence_notify.notify_one();
    };
    if let Some(client) = daemon_client.as_ref().map(Arc::clone) {
        let pending = Arc::clone(&presence_pending);
        let notify = Arc::clone(&presence_notify);
        let cancel = shutdown.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = notify.notified() => {}
                }
                loop {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let next = pending.lock().take();
                    let Some((update, waiters)) = next else { break };
                    let modern = match client.update_desktop_presence_native(update).await {
                        Ok(is_modern) => is_modern,
                        Err(err) => {
                            tracing::debug!(%err, "desktop presence sync failed");
                            false
                        }
                    };
                    for tx in waiters {
                        let _ = tx.send(modern);
                    }
                }
            }
        });
    }

    // Emit initial snapshot / diagnostics cleanly and refresh OS permission status off-loop
    // so slow usernoted/D-Bus/WinRT calls never stall actor startup or message handling.
    let mut cached_perm_summary =
        format_permission_summary(&NotificationPermissionStatusFallback::status());
    {
        let weak_tx = self_weak_tx.clone();
        tauri::async_runtime::spawn(async move {
            let status = run_blocking(|| Ok(query_fresh_permission_status()))
                .await
                .unwrap_or_else(|_| NotificationPermissionStatusFallback::status());
            if let Some(tx) = weak_tx.upgrade() {
                let _ = tx.send(ActorCmd::PermissionSummaryRefreshed(
                    format_permission_summary(&status),
                ));
            }
        });
    }

    let enqueue_diag = |kernel: &ferryx_notify::AttentionKernel,
                        perm_summary: &str,
                        bundle_or_aumid: &Option<String>| {
        let diag = build_diagnostics(kernel, bundle_or_aumid.clone(), perm_summary.to_string());
        *diag_pending.lock() = Some(diag);
        diag_notify.notify_one();
    };
    enqueue_diag(&kernel, &cached_perm_summary, &bundle_or_aumid);

    loop {
        let loop_now = clock.now_ms();
        let sleep_fut = async {
            if let Some(wake_ms) = next_deadline_ms {
                let wait = Duration::from_millis(wake_ms.saturating_sub(loop_now))
                    .min(Duration::from_secs(30));
                tokio::time::sleep(wait).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        let mut effects_to_run: Vec<KernelEffect> = Vec::new();
        let mut reply_after: Option<oneshot::Sender<()>> = None;
        let mut reply_bool_after: Option<(oneshot::Sender<bool>, bool)> = None;

        tokio::select! {
            biased;
            Some(answer) = owner_rx.recv() => {
                let t = clock.now_ms();
                match answer {
                    PairedAnswer::Owner(proxy_id, lookup) => {
                        let retry = ingest_paired_owner(
                            &mut kernel,
                            &mut session_meta,
                            &mut paired_owners,
                            &proxy_id,
                            lookup,
                            t,
                            &mut effects_to_run,
                        );
                        if let Some(client) = daemon_client.clone().filter(|_| retry) {
                            tauri::async_runtime::spawn(retry_paired_owner(
                                client,
                                proxy_id,
                                owner_tx.clone(),
                            ));
                        }
                    }
                    PairedAnswer::Clicked(click, target) => {
                        if click == last_click {
                            navigate_to_target(
                                &app,
                                &*window_router,
                                &paired_owners,
                                target,
                            );
                        }
                    }
                }
            }
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                let t = clock.now_ms();
                match cmd {
                    ActorCmd::GetSnapshot(reply) => {
                        let _ = reply.send(kernel.snapshot());
                    }
                    ActorCmd::GetSettings(reply) => {
                        let _ = reply.send(kernel.settings.clone());
                    }
                    ActorCmd::SetSettings { settings, reply } => {
                        let normalized = settings.normalized();
                        if let Some(path) = settings_path.clone() {
                            let to_save = normalized.clone();
                            let save_res = run_blocking(move || {
                                settings_store::save_settings_to_path(&path, &to_save)
                                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
                            })
                            .await;
                            if let Err(err) = save_res {
                                let _ = reply.send(Err(err.message));
                                continue;
                            }
                        }
                        effects_to_run = kernel.apply(AttentionInput::UpdateSettings(normalized.clone()), t);
                        let _ = app.emit(NOTIFICATION_SETTINGS_CHANGED_EVENT, &normalized);
                        let _ = reply.send(Ok(normalized));
                    }
                    ActorCmd::GetDiagnostics(reply) => {
                        let mut diag = build_diagnostics(
                            &kernel,
                            bundle_or_aumid.clone(),
                            cached_perm_summary.clone(),
                        );
                        let diag_pending = Arc::clone(&diag_pending);
                        let diag_flush = Arc::clone(&diag_flush);
                        let weak_tx = self_weak_tx.clone();
                        tauri::async_runtime::spawn(async move {
                            let status = run_blocking(|| Ok(query_fresh_permission_status()))
                                .await
                                .unwrap_or_else(|_| NotificationPermissionStatusFallback::status());
                            let summary = format_permission_summary(&status);
                            diag.permission_summary = summary.clone();
                            if let Some(tx) = weak_tx.upgrade() {
                                let _ = tx.send(ActorCmd::PermissionSummaryRefreshed(summary));
                            }
                            *diag_pending.lock() = Some(diag.clone());
                            diag_flush.notify_one();
                            let _ = reply.send(diag);
                        });
                    }
                    ActorCmd::PermissionSummaryRefreshed(summary) => {
                        cached_perm_summary = summary;
                        enqueue_diag(&kernel, &cached_perm_summary, &bundle_or_aumid);
                    }
                    ActorCmd::ApplyInput { mut input, reply } => {
                        if let AttentionInput::Observe {
                            interacted_at_ms: Some(ref mut ts),
                            ..
                        } = input
                        {
                            *ts = (*ts).min(t);
                        }
                        if let AttentionInput::Action(AttentionAction::MuteSession { ref session_ref, muted }) = input {
                            if let Some(client) = &daemon_client {
                                let client = Arc::clone(client);
                                let sr = session_ref.clone();
                                tauri::async_runtime::spawn(async move {
                                    let _ = client.session_mute(&sr, muted).await;
                                });
                            }
                        }
                        if let AttentionInput::Action(AttentionAction::Snooze { ref key, until_ms }) = input {
                            forward_triage_to_daemon(daemon_client.as_ref(), key, Some(until_ms), false);
                        } else if let AttentionInput::Action(AttentionAction::Settle { ref key }) = input {
                            forward_triage_to_daemon(daemon_client.as_ref(), key, None, true);
                        }
                        // Both the pane the user leaves and the one now in front were seen.
                        paired_owners.note_seen(kernel.presence.observed_session(t), t);
                        effects_to_run = kernel.apply(input, t);
                        paired_owners.note_seen(kernel.presence.observed_session(t), t);
                        reply_after = reply;
                    }
                    ActorCmd::SubmitMailAlert {
                        account_id,
                        email_id,
                        episode_id,
                        re_alert,
                        title,
                        body,
                        sound,
                    } => {
                        let key = AttentionKey::Mail {
                            account_id: account_id.clone(),
                            email_id: email_id.clone(),
                        };
                        let already_present = !re_alert
                            && kernel.items.get(&key).is_some_and(|item| {
                                item.episode_id.as_deref() == Some(episode_id.as_str())
                                    || matches!(
                                        item.status,
                                        AttentionStatus::Active | AttentionStatus::Acknowledged
                                    )
                            });
                        if !already_present {
                            let mut eff = kernel.apply(
                                AttentionInput::LocalSubmit {
                                    key,
                                    kind: AttentionKind::Mail,
                                    title,
                                    body,
                                    episode_id: Some(episode_id),
                                    target: Some(NavigationTarget::Mail { account_id, email_id }),
                                },
                                t,
                            );
                            if sound == Some(NotificationSound::Silent) {
                                eff.retain(|e| {
                                    !matches!(e, KernelEffect::PlayCustomSound { .. })
                                });
                                for e in &mut eff {
                                    if let KernelEffect::ShowDesktopBanner { sound: s, .. } = e {
                                        *s = false;
                                    }
                                }
                            }
                            effects_to_run = eff;
                        }
                    }
                    ActorCmd::SubmitSystemNoticeChecked {
                        kind,
                        id,
                        title,
                        body,
                        target,
                        reply,
                    } => {
                        let key = AttentionKey::System { kind, id };
                        effects_to_run = kernel.apply(
                            AttentionInput::LocalSubmit {
                                key: key.clone(),
                                kind: kind.attention_kind(),
                                title,
                                body,
                                episode_id: None,
                                target,
                            },
                            t,
                        );
                        let emitted = effects_to_run.iter().any(|e| {
                            matches!(e, KernelEffect::ShowDesktopBanner { key: k, .. } if k == &key)
                        });
                        reply_bool_after = Some((reply, emitted));
                    }
                    ActorCmd::SyncBrowserApprovals(pending) => {
                        let mut current_ids = HashSet::new();
                        for approval in pending {
                            current_ids.insert(approval.id.clone());
                            if !active_browser_approvals.contains(&approval.id) {
                                let mut eff = kernel.apply(
                                    AttentionInput::LocalSubmit {
                                        key: AttentionKey::BrowserApproval {
                                            approval_id: approval.id.clone(),
                                        },
                                        kind: AttentionKind::Approval,
                                        title: approval.title,
                                        body: approval.body,
                                        episode_id: Some(approval.id.clone()),
                                        target: Some(NavigationTarget::BrowserApproval {
                                            approval_id: approval.id,
                                            browser_id: None,
                                        }),
                                    },
                                    t,
                                );
                                effects_to_run.append(&mut eff);
                            }
                        }
                        let removed: Vec<String> = active_browser_approvals
                            .difference(&current_ids)
                            .cloned()
                            .collect();
                        for old_id in removed {
                            let mut eff = kernel.apply(
                                AttentionInput::RemoveItem {
                                    key: AttentionKey::BrowserApproval { approval_id: old_id },
                                },
                                t,
                            );
                            effects_to_run.append(&mut eff);
                        }
                        active_browser_approvals = current_ids;
                    }
                    ActorCmd::HandleOsClick(activation) => {
                        last_click += 1;
                        let ack_key = activation
                            .attention_key
                            .or_else(|| attention_key_for_navigation(&activation.target, &kernel));
                        if let Some(key) = ack_key {
                            effects_to_run = kernel.apply(
                                AttentionInput::Action(AttentionAction::Acknowledge { key }),
                                t,
                            );
                        }
                        let target = activation.target;
                        let unknown = paired_owners
                            .unknown_panes_for(&target, window_router.list_session_ids(&app));
                        match daemon_client.clone().filter(|_| !unknown.is_empty()) {
                            // The daemon has not said yet whose these panes are: ask first.
                            Some(client) => {
                                let click = last_click;
                                let owner_tx = owner_tx.clone();
                                tauri::async_runtime::spawn(async move {
                                    let lookups = unknown.into_iter().map(|proxy_id| async {
                                        let lookup = look_up_paired_owner(&client, &proxy_id).await;
                                        let _ =
                                            owner_tx.send(PairedAnswer::Owner(proxy_id, lookup));
                                    });
                                    futures_util::future::join_all(lookups).await;
                                    let _ = owner_tx.send(PairedAnswer::Clicked(click, target));
                                });
                            }
                            None => navigate_to_target(
                                &app,
                                &*window_router,
                                &paired_owners,
                                target,
                            ),
                        }
                    }
                    ActorCmd::PairedPaneShown(proxy_id, Some(owner)) => {
                        ingest_paired_owner(
                            &mut kernel,
                            &mut session_meta,
                            &mut paired_owners,
                            &proxy_id,
                            OwnerLookup::Found(owner),
                            t,
                            &mut effects_to_run,
                        );
                    }
                    ActorCmd::PairedPaneShown(proxy_id, None) => {
                        if let Some(client) = daemon_client.clone() {
                            if paired_owners.begin_lookup(&proxy_id) {
                                spawn_owner_lookup(client, proxy_id, owner_tx.clone());
                            }
                        }
                    }
                    ActorCmd::IngestRemoteEvent(event)
                        if event.event == ferryx_daemon_client::vault::approvals::VAULT_APPROVALS_EVENT =>
                    {
                        effects_to_run = sync_vault_approvals(
                            &mut kernel,
                            &mut active_vault_approvals,
                            &event.payload,
                            t,
                        );
                    }
                    ActorCmd::IngestRemoteEvent(event) => {
                        match paired_owners.route(event, daemon_client.is_some()) {
                            RoutedEvent::File(event, owner) => {
                                effects_to_run = ingest_routed_event(
                                    &mut kernel,
                                    &mut session_meta,
                                    event,
                                    owner.as_ref(),
                                    t,
                                );
                            }
                            RoutedEvent::Held(look_up) => {
                                // A daemon that does not answer holds only this pane's events.
                                if let Some((proxy_id, client)) = look_up.zip(daemon_client.clone())
                                {
                                    spawn_owner_lookup(client, proxy_id, owner_tx.clone());
                                }
                            }
                        }
                    }
                    ActorCmd::IngestPanelFallback(panel) => {
                        effects_to_run = ingest_panel_snapshot(
                            &mut kernel,
                            &mut session_meta,
                            &panel,
                            t,
                        );
                    }
                    ActorCmd::ResyncPresence { reply } => {
                        let update = DesktopPresenceUpdate {
                            any_focused: kernel.presence.any_focused(),
                            active_recently: kernel.presence.is_desktop_active(t),
                            observed_session: kernel.presence.observed_session(t),
                            windows: kernel.presence.clone(),
                            privacy_silence: kernel.settings.privacy_silence,
                        };
                        enqueue_presence(update, reply);
                        if next_deadline_ms.is_none()
                            && ((kernel.presence.any_focused()
                                && kernel.presence.is_desktop_active(t))
                                || kernel.settings.privacy_silence)
                        {
                            effects_to_run = kernel.apply(AttentionInput::Tick, t);
                        }
                    }
                    ActorCmd::ProbeDelivery { send_test, sound, reply } => {
                        let probe_id = format!("test-{t}");
                        let submit_app_id = app_id.clone();
                        let submit_acts = Arc::clone(&activations);
                        let weak_tx = self_weak_tx.clone();
                        tauri::async_runtime::spawn(async move {
                            let status = run_blocking(|| Ok(query_fresh_permission_status()))
                                .await
                                .unwrap_or_else(|_| NotificationPermissionStatusFallback::status());
                            let permission_summary = format_permission_summary(&status);
                            let (probe, event) = if !status.supported {
                                (
                                    NotificationProbeResult {
                                        outcome: NotificationProbeOutcome::Unsupported,
                                        status,
                                        test_submitted: false,
                                    },
                                    None,
                                )
                            } else if status.is_blocked() {
                                (
                                    NotificationProbeResult {
                                        outcome: NotificationProbeOutcome::BlockedBySystem,
                                        status,
                                        test_submitted: false,
                                    },
                                    None,
                                )
                            } else if status.needs_permission_request() {
                                (
                                    NotificationProbeResult {
                                        outcome: NotificationProbeOutcome::PermissionRequired,
                                        status,
                                        test_submitted: false,
                                    },
                                    None,
                                )
                            } else if !send_test {
                                (
                                    NotificationProbeResult {
                                        outcome: NotificationProbeOutcome::Ready,
                                        status,
                                        test_submitted: false,
                                    },
                                    None,
                                )
                            } else {
                                let key = AttentionKey::System {
                                    kind: SystemNoticeKind::TestProbe,
                                    id: probe_id,
                                };
                                let content = NotificationContent::from_banner(
                                    &key,
                                    &BannerContent {
                                        title: "Ferryx notifications are working".to_string(),
                                        body: "Test notification".to_string(),
                                        target: None,
                                        prompt_action: None,
                                    },
                                    true,
                                    sound == NotificationSound::System,
                                );
                                let submitted = run_blocking(move || {
                                    submit_os_banner(&content, &submit_app_id, submit_acts)
                                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)
                                })
                                .await
                                .is_ok();
                                let event = DiagnosticEvent {
                                    timestamp_ms: t,
                                    kind: "probe_delivery".to_string(),
                                    key: Some(key),
                                    outcome: if submitted {
                                        "submitted".to_string()
                                    } else {
                                        "failed".to_string()
                                    },
                                    detail: None,
                                };
                                (
                                    NotificationProbeResult {
                                        outcome: if submitted {
                                            NotificationProbeOutcome::Submitted
                                        } else {
                                            NotificationProbeOutcome::Failed
                                        },
                                        status,
                                        test_submitted: submitted,
                                    },
                                    Some(event),
                                )
                            };
                            if let Some(tx) = weak_tx.upgrade() {
                                let _ = tx.send(ActorCmd::ProbeCompleted {
                                    permission_summary,
                                    event,
                                });
                            }
                            let _ = reply.send(probe);
                        });
                    }
                    ActorCmd::ProbeCompleted {
                        permission_summary,
                        event,
                    } => {
                        cached_perm_summary = permission_summary;
                        if let Some(event) = event {
                            kernel.diagnostics.push_event(event);
                        }
                        enqueue_diag(&kernel, &cached_perm_summary, &bundle_or_aumid);
                    }
                }
            }
            _ = sleep_fut => {
                next_deadline_ms = None;
                effects_to_run = kernel.apply(
                    AttentionInput::Tick,
                    clock.now_ms(),
                );
            }
        }

        for effect in effects_to_run {
            match effect {
                KernelEffect::PublishSnapshot(snapshot) => {
                    let _ = app.emit(ATTENTION_SNAPSHOT_UPDATED_EVENT, &snapshot);
                    enqueue_diag(&kernel, &cached_perm_summary, &bundle_or_aumid);
                }
                KernelEffect::ShowDesktopBanner {
                    key,
                    content,
                    present_in_foreground,
                    sound,
                } => {
                    let skip_permission_preflight = matches!(
                        &key,
                        AttentionKey::System {
                            kind: SystemNoticeKind::TestProbe,
                            ..
                        }
                    );
                    let native_content = NotificationContent::from_banner(
                        &key,
                        &content,
                        present_in_foreground,
                        sound,
                    );
                    let _ = banner_tx.send(BannerOp::Show {
                        content: native_content,
                        skip_permission_preflight,
                    });
                    enqueue_diag(&kernel, &cached_perm_summary, &bundle_or_aumid);
                }
                KernelEffect::WithdrawDesktopBanner { key } => {
                    let _ = banner_tx.send(BannerOp::Withdraw(key.stable_id()));
                    enqueue_diag(&kernel, &cached_perm_summary, &bundle_or_aumid);
                }
                KernelEffect::PlayCustomSound {
                    path,
                    volume_percent,
                    force,
                } => {
                    if let Some(path) = path {
                        let audio = Arc::clone(&audio);
                        tauri::async_runtime::spawn(async move {
                            let _ = run_blocking(move || {
                                audio.play(&PathBuf::from(path), f32::from(volume_percent), force);
                                Ok(())
                            })
                            .await;
                        });
                    }
                }
                KernelEffect::SetBadgeAndTray { count } => {
                    *badge_wanted.lock() = Some(count);
                    badge_notify.notify_one();
                }
                KernelEffect::ScheduleTimer { wake_at_ms } => {
                    next_deadline_ms = Some(wake_at_ms);
                }
                KernelEffect::EmitMobileClear { structural_key, .. } => {
                    // In embedded-gateway mode, also trigger mobile clear directly when session ref parses.
                    if let Some(session_ref) = session_ref_from_stable_id(&structural_key) {
                        remote_presence.acknowledge_mobile_push(&app, session_ref);
                    }
                }
                KernelEffect::SyncDesktopPresenceToDaemon {
                    any_focused,
                    active_recently,
                    observed_session,
                    privacy_silence,
                } => {
                    let update = DesktopPresenceUpdate {
                        any_focused,
                        active_recently,
                        observed_session,
                        windows: kernel.presence.clone(),
                        privacy_silence,
                    };
                    enqueue_presence(update, None);
                }
                KernelEffect::ForwardAckToDaemon { key, episode_id } => {
                    if let AttentionKey::Session {
                        host_id,
                        backend_session_id,
                    } = key
                    {
                        let sr = format!("{host_id}:{backend_session_id}");
                        remote_presence.acknowledge_mobile_push(&app, sr);
                        if let Some(client) = &daemon_client {
                            let client = Arc::clone(client);
                            let local_host = ferryx_foundation::constants::reference_host_id();
                            tauri::async_runtime::spawn(async move {
                                if host_id == "local" || host_id == local_host {
                                    let _ = client
                                        .acknowledge_agent_outcome_episode(
                                            &backend_session_id,
                                            episode_id,
                                        )
                                        .await;
                                } else {
                                    let _ = client
                                        .send_request(DaemonRequest::AgentControl {
                                            request: AgentControlOp::Acknowledge {
                                                session_id: backend_session_id,
                                                expected_episode: episode_id,
                                            },
                                            host_id: Some(host_id),
                                            supervisor_fence: None,
                                            supervisor_account: None,
                                            supervisor_id: None,
                                        })
                                        .await;
                                }
                            });
                        }
                    }
                }
                KernelEffect::ForwardPromptResponseToDaemon {
                    session_ref,
                    episode_id,
                    choice,
                } => {
                    if let Some(client) = &daemon_client {
                        let client = Arc::clone(client);
                        tauri::async_runtime::spawn(async move {
                            forward_prompt_response(&client, &session_ref, &episode_id, &choice)
                                .await;
                        });
                    }
                }
            }
        }

        if let Some(reply) = reply_after {
            let _ = reply.send(());
        }
        if let Some((reply, value)) = reply_bool_after {
            let _ = reply.send(value);
        }
    }
}

struct NotificationPermissionStatusFallback;
impl NotificationPermissionStatusFallback {
    fn status() -> super::model::NotificationPermissionStatusDto {
        super::model::NotificationPermissionStatusDto::non_authoritative(
            NotificationPlatform::current(),
            false,
        )
    }
}

fn format_permission_summary(status: &super::model::NotificationPermissionStatusDto) -> String {
    if !status.supported {
        return "unsupported".to_string();
    }
    if !status.authoritative {
        return format!("non-authoritative ({:?})", status.platform).to_lowercase();
    }
    format!(
        "{:?} (alerts={:?}, sounds={:?}, badges={:?})",
        status.authorization, status.alerts_enabled, status.sounds_enabled, status.badges_enabled
    )
}

fn build_diagnostics(
    kernel: &ferryx_notify::AttentionKernel,
    bundle_or_aumid: Option<String>,
    permission_summary: String,
) -> NotificationDiagnostics {
    let presence: BTreeMap<_, _> = kernel
        .presence
        .windows
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    NotificationDiagnostics {
        gui_snapshot_present: true,
        bundle_or_aumid,
        permission_summary,
        presence,
        revision: kernel.revision,
        counts: kernel.compute_counts(),
        events: kernel.diagnostics.events.clone(),
    }
}

fn submit_os_banner(
    content: &NotificationContent,
    app_id: &str,
    activations: Arc<NotificationActivations>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let _ = (app_id, activations);
        super::macos_submission::submit_notification(content)
    }
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        super::notify_rust_adapter::submit_notification(content, app_id, activations)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (content, app_id, activations);
        Err("notifications unsupported on this platform".to_string())
    }
}

fn withdraw_os_banner(tag: &str, app_id: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let _ = app_id;
        super::macos_submission::withdraw_by_tag(tag)
    }
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        super::notify_rust_adapter::withdraw_by_tag(tag, app_id)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (tag, app_id);
        Ok(())
    }
}

fn session_ref_from_stable_id(stable_id: &str) -> Option<String> {
    let rest = stable_id.strip_prefix("ferryx.s.")?;
    let (len_str, tail) = rest.split_once(':')?;
    let host_len: usize = len_str.parse().ok()?;
    let (host, after_host) = tail.split_at_checked(host_len)?;
    let sid = after_host.strip_prefix('.')?;
    (!sid.is_empty()).then(|| format!("{host}:{sid}"))
}

fn normalize_host_id(raw_host: &str) -> String {
    let local_host = ferryx_foundation::constants::reference_host_id();
    if raw_host == local_host {
        "local".to_string()
    } else {
        raw_host.to_string()
    }
}

fn split_session_ref(session_ref: &str) -> (String, String) {
    if let Ok(parsed) = SessionRef::parse(session_ref) {
        (
            parsed.host_id().to_string(),
            parsed.backend_session_id().to_string(),
        )
    } else {
        ("local".to_string(), session_ref.to_string())
    }
}

fn split_session_ref_normalized(session_ref: &str) -> (String, String) {
    let (raw_host, backend_session_id) = split_session_ref(session_ref);
    (normalize_host_id(&raw_host), backend_session_id)
}

fn attention_key_for_navigation(
    target: &NavigationTarget,
    kernel: &ferryx_notify::AttentionKernel,
) -> Option<AttentionKey> {
    match target {
        NavigationTarget::Session {
            host_id,
            backend_session_id,
            ..
        } => Some(AttentionKey::Session {
            host_id: host_id.clone(),
            backend_session_id: backend_session_id.clone(),
        }),
        NavigationTarget::Mail {
            account_id,
            email_id,
        } => Some(AttentionKey::Mail {
            account_id: account_id.clone(),
            email_id: email_id.clone(),
        }),
        NavigationTarget::BrowserApproval { approval_id, .. } => {
            Some(AttentionKey::BrowserApproval {
                approval_id: approval_id.clone(),
            })
        }
        NavigationTarget::SupervisorChat { thread_id } => Some(AttentionKey::SupervisorChat {
            thread_id: thread_id.clone(),
        }),
        NavigationTarget::SupervisorDecision { session_ref, .. } => {
            if let Ok(parsed) = SessionRef::parse(session_ref) {
                let normalized_key = AttentionKey::Session {
                    host_id: normalize_host_id(parsed.host_id()),
                    backend_session_id: parsed.backend_session_id().to_string(),
                };
                if kernel.items.contains_key(&normalized_key) {
                    return Some(normalized_key);
                }
                let raw_key = AttentionKey::Session {
                    host_id: parsed.host_id().to_string(),
                    backend_session_id: parsed.backend_session_id().to_string(),
                };
                if kernel.items.contains_key(&raw_key) {
                    return Some(raw_key);
                }
            }
            None
        }
    }
}

fn convert_prompt_action(action: ferryx_agent_control_proto::events::PromptAction) -> PromptAction {
    match action {
        ferryx_agent_control_proto::events::PromptAction::ToolApproval { tool_name, summary } => {
            PromptAction::ToolApproval { tool_name, summary }
        }
        ferryx_agent_control_proto::events::PromptAction::PermissionOverlay { scope } => {
            PromptAction::PermissionOverlay { scope }
        }
        ferryx_agent_control_proto::events::PromptAction::AskOverlay { question, options } => {
            PromptAction::AskOverlay { question, options }
        }
        ferryx_agent_control_proto::events::PromptAction::Questions { count } => {
            PromptAction::Questions { count }
        }
        ferryx_agent_control_proto::events::PromptAction::PlanReview { plan_title } => {
            PromptAction::PlanReview { plan_title }
        }
    }
}

fn forward_triage_to_daemon(
    daemon_client: Option<&Arc<DaemonClient<RegisteredLifecycle>>>,
    key: &AttentionKey,
    snooze_until_ms: Option<u64>,
    settled: bool,
) {
    let Some(client) = daemon_client else { return };
    let AttentionKey::Session {
        host_id,
        backend_session_id,
    } = key
    else {
        return;
    };
    let client = Arc::clone(client);
    let local_host = ferryx_foundation::constants::reference_host_id();
    let target_host = (host_id != "local" && host_id != &local_host).then(|| host_id.clone());
    let payload = ferryx_agent_control_proto::TriagePayload {
        request_id: uuid::Uuid::new_v4().to_string(),
        session_id: backend_session_id.clone(),
        state: if settled {
            ferryx_agent_control_proto::TriageState::Done
        } else if snooze_until_ms.is_some() {
            ferryx_agent_control_proto::TriageState::Snoozed
        } else {
            ferryx_agent_control_proto::TriageState::Open
        },
        snooze_until_ms,
        expected_episode: None,
        expected_revision: None,
    };
    tauri::async_runtime::spawn(async move {
        let _ = client
            .send_request(DaemonRequest::AgentControl {
                request: AgentControlOp::Triage(payload),
                host_id: target_host,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            })
            .await;
    });
}

async fn forward_prompt_response(
    client: &DaemonClient<RegisteredLifecycle>,
    session_ref: &str,
    episode_id: &str,
    choice: &str,
) {
    let (host_id, session_id) = split_session_ref(session_ref);
    let local_host = ferryx_foundation::constants::reference_host_id();
    let remote_host = (host_id != "local" && host_id != local_host).then_some(host_id);

    // A choice answers only the prompt its episode opened, and only as an option that prompt
    // shows: a bare word such as "approve" names none and is left for the terminal.
    let asked = episode_id.strip_prefix("prompt:");
    if remote_host.is_none() {
        if let Ok(Some(prompt)) = client.agent_prompt_get(session_id.clone(), None).await {
            let option_key = prompt
                .options
                .iter()
                .find(|opt| opt.label.eq_ignore_ascii_case(choice) || opt.key == choice)
                .filter(|_| asked == Some(prompt.prompt_id.as_str()))
                .map(|opt| opt.key.clone());
            let Some(key) = option_key else {
                tracing::warn!(%session_id, "notification choice matches no shown option; look at the terminal");
                return;
            };
            let answer = ferryx_daemon_client::daemon::protocol::AgentPromptAnswerInput {
                key: Some(key),
                ..Default::default()
            };
            let _ = client
                .agent_prompt_answer(
                    session_id.clone(),
                    prompt.prompt_id,
                    prompt.screen_revision,
                    answer,
                    None,
                )
                .await;
        }
        let _ = client
            .acknowledge_agent_outcome_episode(&session_id, Some(episode_id.to_string()))
            .await;
    } else {
        if let Ok(DaemonResponse::AgentControlOk { result }) = client
            .send_request(DaemonRequest::AgentControl {
                request: AgentControlOp::Read {
                    session_id: session_id.clone(),
                },
                host_id: remote_host.clone(),
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            })
            .await
        {
            let session = result.get("session");
            let pending = session
                .and_then(|s| s.get("pending"))
                .filter(|v| !v.is_null());
            let prompt_id = pending
                .and_then(|p| p.get("id").or_else(|| p.get("promptId")))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty());
            let screen_revision = session
                .and_then(|s| s.get("screenRevision").and_then(serde_json::Value::as_str))
                .or_else(|| {
                    session.and_then(|s| {
                        s.pointer("/screen/revision")
                            .and_then(serde_json::Value::as_str)
                    })
                })
                .or_else(|| {
                    pending
                        .and_then(|p| p.get("screenRevision").and_then(serde_json::Value::as_str))
                })
                .filter(|s| !s.is_empty());

            if let (Some(prompt_id), Some(screen_revision)) = (prompt_id, screen_revision) {
                let option_index = pending
                    .filter(|_| asked == Some(prompt_id))
                    .and_then(|p| p.get("options"))
                    .and_then(serde_json::Value::as_array)
                    .and_then(|opts| {
                        opts.iter().enumerate().find_map(|(idx, opt)| {
                            let label = opt
                                .as_str()
                                .or_else(|| opt.get("label").and_then(serde_json::Value::as_str));
                            let key = opt.get("key").and_then(serde_json::Value::as_str);
                            let matches = label.is_some_and(|l| l.eq_ignore_ascii_case(choice))
                                || key.is_some_and(|k| k == choice);
                            matches.then_some(idx as u32)
                        })
                    });
                let Some(idx) = option_index else {
                    tracing::warn!(%session_id, "notification choice matches no shown option; look at the terminal");
                    return;
                };
                let answer = ferryx_remote_chat::types::ReferencePromptAnswer {
                    option_index: Some(idx),
                    ..Default::default()
                };
                let _ = client
                    .send_request(DaemonRequest::AgentControl {
                        request: AgentControlOp::Answer {
                            session_id: session_id.clone(),
                            prompt_id: prompt_id.to_string(),
                            screen_revision: screen_revision.to_string(),
                            answer,
                            request_id: Some(uuid::Uuid::new_v4().to_string()),
                        },
                        host_id: remote_host.clone(),
                        supervisor_fence: None,
                        supervisor_account: None,
                        supervisor_id: None,
                    })
                    .await;
            }
        }
        let _ = client
            .send_request(DaemonRequest::AgentControl {
                request: AgentControlOp::Acknowledge {
                    session_id,
                    expected_episode: Some(episode_id.to_string()),
                },
                host_id: remote_host,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            })
            .await;
    }
}

/// Asks the daemon which session of which paired host a proxy id stands for.
async fn look_up_paired_owner(
    client: &DaemonClient<RegisteredLifecycle>,
    proxy_id: &str,
) -> OwnerLookup {
    let lookup = client.paired_terminal_descriptor(proxy_id.to_string());
    match tokio::time::timeout(PAIRED_OWNER_TIMEOUT, lookup).await {
        Ok(Ok(Some(descriptor))) => OwnerLookup::Found((&descriptor).into()),
        Ok(Ok(None)) => OwnerLookup::Unknown,
        Ok(Err(error)) => {
            tracing::debug!(code = %error.code, "paired pane's session lookup failed");
            match error.code.as_str() {
                "TIMEOUT" | "PAIRED_HOST_UNAVAILABLE" => OwnerLookup::Unanswered,
                _ => OwnerLookup::Unknown,
            }
        }
        Err(_) => {
            tracing::debug!("paired pane's session lookup timed out");
            OwnerLookup::Unanswered
        }
    }
}

/// Looks a proxy id's owner up without holding the actor.
fn spawn_owner_lookup(
    client: Arc<DaemonClient<RegisteredLifecycle>>,
    proxy_id: String,
    owner_tx: mpsc::UnboundedSender<PairedAnswer>,
) {
    tauri::async_runtime::spawn(async move {
        let lookup = look_up_paired_owner(&client, &proxy_id).await;
        let _ = owner_tx.send(PairedAnswer::Owner(proxy_id, lookup));
    });
}

/// Repeats a lookup the daemon did not answer until it does, or until the actor is gone.
async fn retry_paired_owner(
    client: Arc<DaemonClient<RegisteredLifecycle>>,
    proxy_id: String,
    owner_tx: mpsc::UnboundedSender<PairedAnswer>,
) {
    loop {
        tokio::select! {
            _ = owner_tx.closed() => return,
            _ = tokio::time::sleep(PAIRED_OWNER_RETRY) => {}
        }
        let lookup = look_up_paired_owner(&client, &proxy_id).await;
        if !matches!(lookup, OwnerLookup::Unanswered) {
            let _ = owner_tx.send(PairedAnswer::Owner(proxy_id, lookup));
            return;
        }
    }
}

/// Raises the window that shows `target` and opens it there.
fn navigate_to_target<R: Runtime>(
    app: &AppHandle<R>,
    window_router: &impl NotificationWindowRouter<R>,
    paired_owners: &PairedOwners,
    target: NavigationTarget,
) {
    let owned = window_router.list_session_ids(app);
    let pane_session_id =
        paired_owners.proxy_id_of(&target, |proxy_id| owned.iter().any(|id| id == proxy_id));
    window_router.dispatch_attention_navigation(app, target, pane_session_id);
}

/// Takes in what the daemon said about a proxy id: what was filed under it goes to its owner, then
/// the held events follow. Returns whether the lookup has to be retried.
fn ingest_paired_owner(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<(String, String), CachedSessionMeta>,
    paired_owners: &mut PairedOwners,
    proxy_id: &str,
    lookup: OwnerLookup,
    now_ms: u64,
    effects: &mut Vec<KernelEffect>,
) -> bool {
    let settled = paired_owners.settle(proxy_id, lookup);
    if let Some(owner) = &settled.owner {
        let proxy_meta = session_meta.remove(&("local".to_string(), proxy_id.to_string()));
        let meta = session_meta
            .entry((owner.host_id.clone(), owner.session_id.clone()))
            .or_default();
        if meta.agent.is_none() {
            meta.agent = proxy_meta.and_then(|meta| meta.agent);
        }
        let from = AttentionKey::Session {
            host_id: "local".to_string(),
            backend_session_id: proxy_id.to_string(),
        };
        let to = AttentionKey::Session {
            host_id: owner.host_id.clone(),
            backend_session_id: owner.session_id.clone(),
        };
        let owner_knows_better = meta.reported_by_owner
            && kernel
                .items
                .get(&from)
                .is_some_and(|item| item.kind.is_agent());
        let input = if owner_knows_better {
            AttentionInput::RemoveItem { key: from }
        } else {
            let seen_at_ms = to
                .session_ref()
                .and_then(|session_ref| paired_owners.seen_at_ms.get(&session_ref).copied());
            AttentionInput::MoveItem {
                from,
                to,
                seen_at_ms,
            }
        };
        effects.extend(kernel.apply(input, now_ms));
    }
    for event in settled.held {
        effects.extend(ingest_routed_event(
            kernel,
            session_meta,
            event,
            settled.owner.as_ref(),
            now_ms,
        ));
    }
    settled.retry
}

/// Files a daemon event, under the session of `owner` when a paired pane's proxy raised it.
fn ingest_routed_event(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<(String, String), CachedSessionMeta>,
    event: DaemonRemoteEvent,
    owner: Option<&PairedOwner>,
    now_ms: u64,
) -> Vec<KernelEffect> {
    match owner {
        Some(owner) => ingest_paired_pane_event(kernel, session_meta, event, owner, now_ms),
        None => ingest_daemon_event(kernel, session_meta, "local", event, now_ms),
    }
}

/// Files an event of a paired pane's proxy under the session its owner runs, so the pane has one
/// item. Agent state the owner reports itself wins over what this daemon reads from the output.
fn ingest_paired_pane_event(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<(String, String), CachedSessionMeta>,
    mut event: DaemonRemoteEvent,
    owner: &PairedOwner,
    now_ms: u64,
) -> Vec<KernelEffect> {
    let meta_key = (owner.host_id.clone(), owner.session_id.clone());
    let reported_by_owner = session_meta.entry(meta_key).or_default().reported_by_owner;

    if event.event == ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED {
        let key = AttentionKey::Session {
            host_id: owner.host_id.clone(),
            backend_session_id: owner.session_id.clone(),
        };
        let is_non_agent = kernel
            .items
            .get(&key)
            .is_some_and(|item| !item.kind.is_agent());
        if is_non_agent {
            // Closing the local paired pane removes only its local Bell/OSC item while keeping
            // `session_meta[(owner.host_id, owner.session_id)]` (including `reported_by_owner`)
            // intact because the remote session itself stays alive.
            return kernel.apply(AttentionInput::RemoveItem { key }, now_ms);
        }
        if reported_by_owner {
            // Closing the pane here does not end the owner-reported session there.
            return Vec::new();
        }
    } else if reported_by_owner
        && event.event == ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
    {
        return Vec::new();
    }

    event.payload["sessionId"] = serde_json::Value::String(owner.session_id.clone());
    ingest_daemon_event(kernel, session_meta, &owner.host_id, event, now_ms)
}

/// Shows one notice per pending vault approval and withdraws it once the request is answered.
fn sync_vault_approvals(
    kernel: &mut ferryx_notify::AttentionKernel,
    active: &mut HashSet<String>,
    pending: &serde_json::Value,
    now_ms: u64,
) -> Vec<KernelEffect> {
    let key = |id: &str| AttentionKey::System {
        kind: SystemNoticeKind::VaultApproval,
        id: id.to_string(),
    };
    let mut effects = Vec::new();
    let mut current = HashSet::new();
    for approval in pending.as_array().into_iter().flatten() {
        let Some(id) = approval.get("id").and_then(|id| id.as_str()) else {
            continue;
        };
        current.insert(id.to_string());
        if active.contains(id) {
            continue;
        }
        effects.append(&mut kernel.apply(
            AttentionInput::LocalSubmit {
                key: key(id),
                kind: AttentionKind::System,
                title: "Vault approval needed".to_string(),
                body: truncate_text(
                    &sanitize_text(&ferryx_daemon_client::vault::approvals::describe(approval)),
                    MAX_BODY_LEN,
                ),
                episode_id: Some(id.to_string()),
                target: None,
            },
            now_ms,
        ));
    }
    for answered in active.difference(&current) {
        effects
            .append(&mut kernel.apply(AttentionInput::RemoveItem { key: key(answered) }, now_ms));
    }
    *active = current;
    effects
}

/// How long a command ran: `12s`, `2m 5s` or `1h 3m`.
fn command_duration(duration_ms: u64) -> String {
    let seconds = duration_ms / 1_000;
    match (seconds / 3_600, seconds / 60 % 60, seconds % 60) {
        (0, 0, seconds) => format!("{seconds}s"),
        (0, minutes, seconds) => format!("{minutes}m {seconds}s"),
        (hours, minutes, _) => format!("{hours}h {minutes}m"),
    }
}

fn ingest_daemon_event(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<(String, String), CachedSessionMeta>,
    host_id: &str,
    event: DaemonRemoteEvent,
    now_ms: u64,
) -> Vec<KernelEffect> {
    match event.event.as_str() {
        ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL => {
            let Some(session_id) = event
                .payload
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return Vec::new();
            };
            let meta = session_meta.get(&(host_id.to_string(), session_id.clone()));
            let workspace_label = meta.and_then(|m| m.workspace_id.clone());
            let terminal_title = meta.and_then(|m| m.title.clone());
            let body = match (&workspace_label, &terminal_title) {
                (Some(ws), Some(title)) => format!("{ws} · {title}"),
                (Some(ws), None) => ws.clone(),
                (None, Some(title)) => title.clone(),
                (None, None) => "A terminal rang the bell".to_string(),
            };
            let key = AttentionKey::Session {
                host_id: host_id.to_string(),
                backend_session_id: session_id.clone(),
            };
            kernel.apply(
                AttentionInput::TerminalBell {
                    key,
                    title: "Terminal needs attention".to_string(),
                    body: truncate_text(&sanitize_text(&body), MAX_BODY_LEN),
                    workspace_label: workspace_label.clone(),
                    worktree_label: None,
                    target: Some(NavigationTarget::Session {
                        host_id: host_id.to_string(),
                        backend_session_id: session_id,
                        workspace_hint: workspace_label,
                    }),
                },
                now_ms,
            )
        }
        ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_DESKTOP_NOTIFICATION => {
            let Some(session_id) = event
                .payload
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return Vec::new();
            };
            let title = event
                .payload
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Terminal notification");
            let body = event
                .payload
                .get("body")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let meta = session_meta.get(&(host_id.to_string(), session_id.clone()));
            let key = AttentionKey::Session {
                host_id: host_id.to_string(),
                backend_session_id: session_id.clone(),
            };
            kernel.apply(
                AttentionInput::OscNotification {
                    key,
                    title: truncate_text(&sanitize_text(title), MAX_TITLE_LEN),
                    body: truncate_text(&sanitize_text(body), MAX_BODY_LEN),
                    target: Some(NavigationTarget::Session {
                        host_id: host_id.to_string(),
                        backend_session_id: session_id,
                        workspace_hint: meta.and_then(|m| m.workspace_id.clone()),
                    }),
                },
                now_ms,
            )
        }
        ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_COMMAND_FINISHED => {
            let Some(session_id) = event
                .payload
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return Vec::new();
            };
            let command = event
                .payload
                .get("command")
                .and_then(|v| v.as_str())
                .map(sanitize_text)
                .filter(|command| !command.is_empty());
            let exit_code = event.payload.get("exitCode").and_then(|v| v.as_i64());
            let duration_ms = event
                .payload
                .get("durationMs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let meta = session_meta.get(&(host_id.to_string(), session_id.clone()));
            let workspace_label = meta.and_then(|m| m.workspace_id.clone());
            let label = command
                .or_else(|| meta.and_then(|m| m.title.as_deref()).map(sanitize_text))
                .unwrap_or_else(|| "Shell command".to_string());
            let failed = exit_code.filter(|code| *code != 0);
            let outcome = match failed {
                Some(code) => format!("exit {code} after {}", command_duration(duration_ms)),
                None => command_duration(duration_ms),
            };
            // The outcome leads so a long command line cannot push it out of the banner.
            kernel.apply(
                AttentionInput::CommandFinished {
                    key: AttentionKey::Session {
                        host_id: host_id.to_string(),
                        backend_session_id: session_id.clone(),
                    },
                    title: if failed.is_some() {
                        "Command failed".to_string()
                    } else {
                        "Command finished".to_string()
                    },
                    body: truncate_text(&format!("{outcome} · {label}"), MAX_BODY_LEN),
                    workspace_label: workspace_label.clone(),
                    target: Some(NavigationTarget::Session {
                        host_id: host_id.to_string(),
                        backend_session_id: session_id,
                        workspace_hint: workspace_label,
                    }),
                },
                now_ms,
            )
        }
        ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA => {
            let payload_supervisor_owned = event
                .payload
                .get("supervisorOwned")
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            let payload_turn_duration_ms = event
                .payload
                .get("turnDurationMs")
                .and_then(serde_json::Value::as_u64);
            let Ok(delta) = serde_json::from_value::<AgentAttentionDeltaPayload>(event.payload)
            else {
                return Vec::new();
            };
            let meta = session_meta
                .entry((host_id.to_string(), delta.session_id.clone()))
                .or_default();
            if delta.agent.is_some() {
                meta.agent = delta.agent.clone();
            }
            let supervisor_owned = payload_supervisor_owned || meta.supervisor_owned;
            let workspace_label = meta.workspace_id.clone();

            let kind = if delta.read || supervisor_owned {
                None
            } else {
                match delta.state {
                    AgentControlState::Working => None,
                    AgentControlState::Blocked => Some(match delta.kind.as_deref() {
                        Some("approval" | "plan") => AttentionKind::Approval,
                        _ => AttentionKind::Question,
                    }),
                    AgentControlState::Idle => match delta.outcome {
                        Some(AgentOutcome::Error) => Some(AttentionKind::Failed),
                        Some(AgentOutcome::Done) => Some(AttentionKind::Completed),
                        None if delta.completed_at_ms.is_some()
                            && delta
                                .episode_id
                                .as_deref()
                                .is_some_and(|id| id.starts_with("done:")) =>
                        {
                            Some(AttentionKind::Completed)
                        }
                        _ => None,
                    },
                    AgentControlState::Unknown => match delta.outcome {
                        Some(AgentOutcome::Error) => Some(AttentionKind::Failed),
                        _ => None,
                    },
                }
            };

            let agent_label = delta.agent.clone().or_else(|| meta.agent.clone());
            let agent_display = agent_label
                .as_deref()
                .map(sanitize_text)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Agent".to_string());
            let (title, fallback_body) = match kind {
                Some(AttentionKind::Approval | AttentionKind::Question) => (
                    format!("{agent_display} needs input"),
                    "Input or approval needed",
                ),
                Some(AttentionKind::Failed) => (
                    format!("{agent_display} stopped with an error"),
                    "Check terminal output",
                ),
                Some(AttentionKind::Completed) => {
                    (format!("{agent_display} finished"), "Task complete")
                }
                _ => (String::new(), ""),
            };
            let body = workspace_label
                .as_deref()
                .map(sanitize_text)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| fallback_body.to_string());

            let turn_duration_ms = payload_turn_duration_ms.or_else(|| {
                match (delta.state_since_ms, delta.completed_at_ms) {
                    (Some(since), Some(done)) if done >= since => Some((done - since) as u64),
                    _ => None,
                }
            });
            let active_snooze = delta.snooze_until_ms.filter(|&u| u > now_ms);
            let initial_triage = if let Some(until_ms) = active_snooze {
                Some(InitialTriage::Snoozed { until_ms })
            } else if delta.settled_at_ms.is_some() {
                Some(InitialTriage::Settled)
            } else {
                None
            };
            let key = AttentionKey::Session {
                host_id: host_id.to_string(),
                backend_session_id: delta.session_id.clone(),
            };
            let suppressed = initial_triage.is_some();
            kernel.apply(
                AttentionInput::SessionState {
                    key,
                    episode_id: delta.episode_id,
                    kind,
                    title: truncate_text(&title, MAX_TITLE_LEN),
                    body: truncate_text(&body, MAX_BODY_LEN),
                    workspace_label: workspace_label.clone(),
                    worktree_label: None,
                    agent_label,
                    target: Some(NavigationTarget::Session {
                        host_id: host_id.to_string(),
                        backend_session_id: delta.session_id,
                        workspace_hint: workspace_label,
                    }),
                    prompt_action: delta.prompt_action.map(convert_prompt_action),
                    turn_duration_ms,
                    suppressed,
                    initial_triage,
                },
                now_ms,
            )
        }
        ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED => {
            let Some(session_id) = event
                .payload
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return Vec::new();
            };
            session_meta.remove(&(host_id.to_string(), session_id.clone()));
            kernel.apply(
                AttentionInput::RemoveItem {
                    key: AttentionKey::Session {
                        host_id: host_id.to_string(),
                        backend_session_id: session_id,
                    },
                },
                now_ms,
            )
        }
        ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_SESSION_EXITED => {
            let Some(session_id) = event
                .payload
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return Vec::new();
            };
            let meta = session_meta.get(&(host_id.to_string(), session_id.clone()));
            if meta.is_some_and(|m| m.supervisor_owned) {
                return Vec::new();
            }
            let agent_label = meta.and_then(|m| m.agent.clone());
            let workspace_label = meta.and_then(|m| m.workspace_id.clone()).or_else(|| {
                event
                    .payload
                    .get("workspaceId")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            });
            let failed_with = event
                .payload
                .get("exitCode")
                .and_then(|v| v.as_i64())
                .filter(|code| *code != 0);
            let mut details: Vec<String> = workspace_label.iter().cloned().collect();
            details.extend(meta.and_then(|m| m.title.clone()));
            details.extend(failed_with.map(|code| format!("exit code {code}")));
            let body = if details.is_empty() {
                "The terminal process ended".to_string()
            } else {
                details.join(" · ")
            };
            let title = match agent_label.as_deref().map(sanitize_text) {
                Some(agent) if !agent.is_empty() => format!("{agent} session ended"),
                _ => "Terminal session ended".to_string(),
            };
            kernel.apply(
                AttentionInput::SessionExited {
                    key: AttentionKey::Session {
                        host_id: host_id.to_string(),
                        backend_session_id: session_id.clone(),
                    },
                    title: truncate_text(&title, MAX_TITLE_LEN),
                    body: truncate_text(&sanitize_text(&body), MAX_BODY_LEN),
                    workspace_label: workspace_label.clone(),
                    agent_label,
                    target: Some(NavigationTarget::Session {
                        host_id: host_id.to_string(),
                        backend_session_id: session_id,
                        workspace_hint: workspace_label,
                    }),
                },
                now_ms,
            )
        }
        SUPERVISOR_PANEL_EVENT => {
            ingest_supervisor_panel_frame(kernel, session_meta, &event.payload, now_ms)
        }
        _ => Vec::new(),
    }
}

fn ingest_supervisor_panel_frame(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<(String, String), CachedSessionMeta>,
    payload: &serde_json::Value,
    now_ms: u64,
) -> Vec<KernelEffect> {
    let kind = payload.get("type").and_then(|v| v.as_str());
    match kind {
        Some("panel.session") => {
            if let Some(session) = payload.get("session") {
                ingest_fleet_session(kernel, session_meta, session, now_ms)
            } else {
                Vec::new()
            }
        }
        Some("panel.sessionRemoved") => {
            let Some(session_ref) = payload.get("sessionRef").and_then(|v| v.as_str()) else {
                return Vec::new();
            };
            let (normalized_host, backend_session_id) = split_session_ref_normalized(session_ref);
            session_meta.remove(&(normalized_host.clone(), backend_session_id.clone()));
            kernel.apply(
                AttentionInput::RemoveItem {
                    key: AttentionKey::Session {
                        host_id: normalized_host,
                        backend_session_id,
                    },
                },
                now_ms,
            )
        }
        _ => Vec::new(),
    }
}

fn parse_session_ref_key(session: &serde_json::Value) -> Option<(String, String)> {
    let session_ref = session.get("sessionRef").and_then(|v| v.as_str())?;
    Some(split_session_ref_normalized(session_ref))
}

fn ingest_panel_snapshot(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<(String, String), CachedSessionMeta>,
    panel: &serde_json::Value,
    now_ms: u64,
) -> Vec<KernelEffect> {
    let Some(sessions) = panel.get("sessions").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut present_keys = HashSet::new();
    let mut effects = Vec::new();
    for session in sessions {
        if let Some((host_id, backend_session_id)) = parse_session_ref_key(session) {
            present_keys.insert(AttentionKey::Session {
                host_id,
                backend_session_id,
            });
        }
        effects.extend(ingest_fleet_session(kernel, session_meta, session, now_ms));
    }
    let stale_keys: Vec<AttentionKey> = kernel
        .items
        .iter()
        .filter(|(key, item)| {
            matches!(key, AttentionKey::Session { .. })
                && item.kind.is_agent()
                && !present_keys.contains(*key)
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in stale_keys {
        if let AttentionKey::Session {
            ref host_id,
            ref backend_session_id,
        } = key
        {
            session_meta.remove(&(host_id.clone(), backend_session_id.clone()));
        }
        effects.extend(kernel.apply(AttentionInput::RemoveItem { key }, now_ms));
    }
    effects
}

fn ingest_fleet_session(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<(String, String), CachedSessionMeta>,
    session: &serde_json::Value,
    now_ms: u64,
) -> Vec<KernelEffect> {
    let Some((host_id, backend_session_id)) = parse_session_ref_key(session) else {
        return Vec::new();
    };
    let agent = session
        .get("agent")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let workspace_id = session
        .get("workspaceId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let title_str = session
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let ownership = session
        .pointer("/attention/axes/ownership")
        .and_then(|v| v.as_str());
    let supervisor_owned = ownership == Some("supervisor");

    session_meta.insert(
        (host_id.clone(), backend_session_id.clone()),
        CachedSessionMeta {
            agent: agent.clone(),
            workspace_id: workspace_id.clone(),
            title: title_str.clone(),
            reported_by_owner: host_id != "local",
            supervisor_owned,
        },
    );

    // Local sessions receive authoritative real-time deltas from `DAEMON_EVENT_AGENT_ATTENTION_DELTA`;
    // however, on older daemons (panel fallback), this also populates local sessions.
    let state_str = session
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let demand = session
        .pointer("/attention/axes/demand")
        .and_then(|v| v.as_str());
    let read = session
        .pointer("/attention/axes/read")
        .and_then(|v| v.as_str())
        == Some("read")
        || session.get("read").and_then(|v| v.as_bool()) == Some(true);
    let completion = session
        .pointer("/attention/axes/completion")
        .and_then(|v| v.as_str());
    let outcome = session.get("outcome").and_then(|v| v.as_str());
    let episode_id = session
        .get("episodeId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let settled_at_ms = session.get("settledAtMs").and_then(|v| v.as_u64());
    let snooze_until_ms = session.get("snoozeUntilMs").and_then(|v| v.as_u64());
    let prompt_action = session
        .get("promptAction")
        .and_then(|v| {
            serde_json::from_value::<ferryx_agent_control_proto::events::PromptAction>(v.clone())
                .ok()
        })
        .map(convert_prompt_action);
    let turn_duration_ms = session.get("turnDurationMs").and_then(|v| v.as_u64());

    let kind = if read || supervisor_owned {
        None
    } else {
        match state_str {
            "working" => None,
            "blocked" => Some(match demand {
                Some("approval") => AttentionKind::Approval,
                _ => AttentionKind::Question,
            }),
            "idle" => match (demand, outcome, completion) {
                (Some("error"), _, _) | (_, Some("error"), _) => Some(AttentionKind::Failed),
                (_, Some("done"), _) | (_, None, Some("reported")) => {
                    Some(AttentionKind::Completed)
                }
                _ => None,
            },
            _ => match (demand, outcome) {
                (Some("error"), _) | (_, Some("error")) => Some(AttentionKind::Failed),
                _ => None,
            },
        }
    };

    let agent_display = agent
        .as_deref()
        .map(sanitize_text)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Agent".to_string());
    let (title, fallback_body) = match kind {
        Some(AttentionKind::Approval | AttentionKind::Question) => (
            format!("{agent_display} needs input"),
            "Input or approval needed",
        ),
        Some(AttentionKind::Failed) => (
            format!("{agent_display} stopped with an error"),
            "Check terminal output",
        ),
        Some(AttentionKind::Completed) => (format!("{agent_display} finished"), "Task complete"),
        _ => (String::new(), ""),
    };
    let body = workspace_id
        .as_deref()
        .or(title_str.as_deref())
        .map(sanitize_text)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_body.to_string());

    let active_snooze = snooze_until_ms.filter(|&u| u > now_ms);
    let initial_triage = if let Some(until_ms) = active_snooze {
        Some(InitialTriage::Snoozed { until_ms })
    } else if settled_at_ms.is_some() {
        Some(InitialTriage::Settled)
    } else {
        None
    };
    let key = AttentionKey::Session {
        host_id: host_id.clone(),
        backend_session_id: backend_session_id.clone(),
    };
    if kind.is_none()
        && kernel
            .items
            .get(&key)
            .is_some_and(|existing| !existing.kind.is_agent())
    {
        return Vec::new();
    }
    let suppressed = initial_triage.is_some();
    kernel.apply(
        AttentionInput::SessionState {
            key,
            episode_id,
            kind,
            title: truncate_text(&title, MAX_TITLE_LEN),
            body: truncate_text(&body, MAX_BODY_LEN),
            workspace_label: workspace_id.clone(),
            worktree_label: None,
            agent_label: agent,
            target: Some(NavigationTarget::Session {
                host_id,
                backend_session_id,
                workspace_hint: workspace_id,
            }),
            prompt_action,
            turn_duration_ms,
            suppressed,
            initial_triage,
        },
        now_ms,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::{Listener, Manager};

    const TEST_ATTENTION_NAVIGATE_EVENT: &str = "attention_navigate";

    #[derive(Default)]
    struct TestOwners(Mutex<HashMap<String, String>>);

    struct TestWindowRouter;

    impl NotificationWindowRouter<tauri::test::MockRuntime> for TestWindowRouter {
        fn dispatch_attention_navigation(
            &self,
            app: &AppHandle<tauri::test::MockRuntime>,
            target: NavigationTarget,
            pane_session_id: Option<&str>,
        ) -> Option<String> {
            let sid = pane_session_id.or_else(|| match &target {
                NavigationTarget::Session {
                    backend_session_id, ..
                } => Some(backend_session_id.as_str()),
                _ => None,
            });
            let label = sid
                .and_then(|s| {
                    app.try_state::<TestOwners>()
                        .and_then(|o| o.0.lock().get(s).cloned())
                })
                .unwrap_or_else(|| crate::tray::MAIN_WINDOW_LABEL.to_string());
            let _ = app.emit_to(label.as_str(), TEST_ATTENTION_NAVIGATE_EVENT, &target);
            Some(label)
        }

        fn list_session_ids(&self, app: &AppHandle<tauri::test::MockRuntime>) -> Vec<String> {
            app.try_state::<TestOwners>()
                .map(|owners| owners.0.lock().keys().cloned().collect())
                .unwrap_or_default()
        }
    }

    fn test_actor() -> (
        tauri::App<tauri::test::MockRuntime>,
        DesktopNotificationActor,
        tempfile::TempDir,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let app = tauri::test::mock_builder()
            .manage(TestOwners::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let main = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .unwrap();
        let _ = main;
        let activations = Arc::new(NotificationActivations::new());
        let actor = DesktopNotificationActor::start_with_hooks(
            app.handle().clone(),
            None,
            activations,
            Some(dir.path().join("notification-settings.json")),
            Some(dir.path().join("notification-diagnostics.json")),
            Arc::new(TestWindowRouter),
            Arc::new(NoopRemotePresenceHook),
        );
        (app, actor, dir)
    }

    #[tokio::test]
    async fn actor_persists_settings_and_emits_snapshot_updates() {
        let (app, actor, dir) = test_actor();
        let mut settings = actor.get_settings().await;
        assert!(settings.enabled);
        settings.include_mail_in_dock_badge = true;
        settings.terminal_bell = true;

        let saved = actor.set_settings(settings.clone()).await.unwrap();
        assert_eq!(saved, settings);
        assert!(dir.path().join("notification-settings.json").is_file());

        let (tx, rx) = std::sync::mpsc::channel();
        app.listen(ATTENTION_SNAPSHOT_UPDATED_EVENT, move |ev| {
            let _ = tx.send(ev.payload().to_string());
        });

        actor
            .submit_mail_alert(
                "acc-1".into(),
                "msg-1".into(),
                "Alice".into(),
                "Hello".into(),
                None,
            )
            .await;
        let snap = actor.get_snapshot().await;
        assert_eq!(snap.counts.mail_badge, 1);
        assert_eq!(snap.counts.dock_badge, 1);
        let raw_ev = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("snapshot event emitted");
        let decoded: AttentionSnapshot = serde_json::from_str(&raw_ev).unwrap();
        assert_eq!(decoded.counts.dock_badge, 1);
        // The diagnostics writer runs on its own task after the snapshot event.
        let diagnostics = dir.path().join("notification-diagnostics.json");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !diagnostics.is_file() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("diagnostics written");
    }

    #[tokio::test]
    async fn actor_deduplicates_duplicate_mail_alerts_and_handles_os_click_navigation() {
        let (app, actor, _dir) = test_actor();
        let secondary =
            tauri::WebviewWindowBuilder::new(&app, "ws-2", tauri::WebviewUrl::default())
                .build()
                .unwrap();
        app.state::<TestOwners>()
            .0
            .lock()
            .insert("bk-42".to_string(), "ws-2".to_string());

        let (nav_tx, nav_rx) = std::sync::mpsc::channel();
        secondary.listen(TEST_ATTENTION_NAVIGATE_EVENT, move |ev| {
            let _ = nav_tx.send(ev.payload().to_string());
        });

        actor.ingest_remote_event(DaemonRemoteEvent {
            event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                .to_string(),
            payload: serde_json::json!({
                "sequence": 1,
                "sessionId": "bk-42",
                "state": "blocked",
                "stateSource": "provider",
                "agent": "Claude",
                "episodeId": "ep-42",
                "kind": "approval",
                "read": false
            }),
        });

        let snap = actor.get_snapshot().await;
        assert_eq!(snap.counts.dock_badge, 1);
        assert_eq!(snap.stage.len(), 1);

        let nav = NavigationTarget::Session {
            host_id: "local".into(),
            backend_session_id: "bk-42".into(),
            workspace_hint: None,
        };
        actor.handle_os_click(nav.clone());

        let delivered = nav_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ws-2 receives attention_navigate");
        let parsed: NavigationTarget = serde_json::from_str(&delivered).unwrap();
        assert_eq!(parsed, nav);

        let after = actor.get_snapshot().await;
        assert_eq!(after.counts.dock_badge, 0);
    }

    #[tokio::test]
    async fn read_supervisor_completion_and_snooze_poll_invariants() {
        let (_app, actor, _dir) = test_actor();
        // 1. Remote panel session with completion == reported (no outcome), unread -> Completed (after settle).
        actor.ingest_panel_fallback(serde_json::json!({
            "sessions": [
                {
                    "sessionRef": "mac-2:bk-rep",
                    "state": "idle",
                    "agent": "Codex",
                    "workspaceId": "ws-rep",
                    "episodeId": "ep-rep",
                    "turnDurationMs": 95000,
                    "attention": {
                        "axes": {
                            "demand": "none",
                            "activity": "stopped",
                            "completion": "reported",
                            "read": "unread",
                            "ownership": "owner"
                        }
                    }
                },
                {
                    "sessionRef": "mac-2:bk-sup",
                    "state": "blocked",
                    "agent": "Claude",
                    "episodeId": "ep-sup",
                    "attention": {
                        "axes": {
                            "demand": "approval",
                            "activity": "stopped",
                            "completion": "none",
                            "read": "unread",
                            "ownership": "supervisor"
                        }
                    }
                }
            ]
        }));
        let snap1 = actor.get_snapshot().await;
        // Supervisor-owned session is excluded from owner alerts.
        assert_eq!(snap1.counts.dock_badge, 0);

        // 2. Delta with read: true on Blocked clears existing active episode.
        actor.ingest_remote_event(DaemonRemoteEvent {
            event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                .to_string(),
            payload: serde_json::json!({
                "sequence": 1,
                "sessionId": "bk-rep",
                "state": "blocked",
                "stateSource": "provider",
                "agent": "Codex",
                "episodeId": "ep-blk",
                "kind": "approval",
                "read": false
            }),
        });
        assert_eq!(actor.get_snapshot().await.counts.dock_badge, 1);
        actor.ingest_remote_event(DaemonRemoteEvent {
            event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                .to_string(),
            payload: serde_json::json!({
                "sequence": 2,
                "sessionId": "bk-rep",
                "state": "blocked",
                "stateSource": "provider",
                "agent": "Codex",
                "episodeId": "ep-blk",
                "kind": "approval",
                "read": true
            }),
        });
        assert_eq!(actor.get_snapshot().await.counts.dock_badge, 0);

        // 3. Cold-restore snoozed item does not re-bump revision across repeated panel polls.
        let future_snooze = unix_now_ms() + 600_000;
        let poll_payload = serde_json::json!({
            "sessions": [{
                "sessionRef": "mac-2:bk-snz",
                "state": "blocked",
                "agent": "Claude",
                "episodeId": "ep-snz",
                "snoozeUntilMs": future_snooze,
                "attention": {
                    "axes": {
                        "demand": "question",
                        "activity": "stopped",
                        "completion": "none",
                        "read": "unread",
                        "ownership": "owner"
                    }
                }
            }]
        });
        actor.ingest_panel_fallback(poll_payload.clone());
        let rev_before = actor.get_snapshot().await.revision;
        actor.ingest_panel_fallback(poll_payload);
        let snap_after = actor.get_snapshot().await;
        assert_eq!(snap_after.revision, rev_before);
        assert_eq!(snap_after.counts.dock_badge, 0);

        // 4. Removing session from panel prunes stale AttentionKey::Session.
        actor.ingest_panel_fallback(serde_json::json!({ "sessions": [] }));
        assert!(actor.get_snapshot().await.items.is_empty());

        // 5. Reminder re-alerts even after mail item was acknowledged.
        actor
            .submit_mail_alert(
                "acc-1".into(),
                "m-1".into(),
                "Alice".into(),
                "Hello".into(),
                Some(NotificationSound::Silent),
            )
            .await;
        assert_eq!(actor.get_snapshot().await.counts.mail_badge, 1);
        actor.dispatch_action(AttentionAction::AcknowledgeAll).await;
        assert_eq!(actor.get_snapshot().await.counts.mail_badge, 0);
        actor
            .submit_mail_reminder(
                "acc-1".into(),
                "m-1".into(),
                "reminderTriggered:rem-1".into(),
                "Mail reminder".into(),
                "Follow up".into(),
                Some(NotificationSound::Silent),
            )
            .await;
        assert_eq!(actor.get_snapshot().await.counts.mail_badge, 1);
    }

    #[test]
    fn a_session_that_died_in_the_background_is_notified_once() {
        let mut kernel = ferryx_notify::AttentionKernel::default();
        let mut session_meta = HashMap::new();
        let mut ingest = |event: &str, payload: serde_json::Value, now_ms: u64| {
            ingest_daemon_event(
                &mut kernel,
                &mut session_meta,
                "local",
                DaemonRemoteEvent {
                    event: event.to_string(),
                    payload,
                },
                now_ms,
            )
        };
        let died = serde_json::json!({
            "sessionId": "bk-died",
            "workspaceId": "ferryx",
            "exitCode": 137
        });
        let exited = ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_SESSION_EXITED;
        let effects = ingest(exited, died.clone(), 1_000);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            KernelEffect::ShowDesktopBanner { content, .. }
                if content.body.contains("ferryx") && content.body.contains("137")
        )));
        assert!(!ingest(exited, died, 1_100)
            .iter()
            .any(|effect| matches!(effect, KernelEffect::ShowDesktopBanner { .. })));

        let key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-died".into(),
        };
        assert_eq!(kernel.items[&key].kind, AttentionKind::SessionDied);
        assert!(kernel.items[&key].status.is_active());
    }

    #[test]
    fn delta_hook_completion_without_outcome_triggers_completed_attention() {
        let mut kernel = ferryx_notify::AttentionKernel::default();
        let mut session_meta = HashMap::new();

        // Hook completion: state=idle, outcome=None, completedAtMs=Some, episodeId="done:..."
        let effects = ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                    .to_string(),
                payload: serde_json::json!({
                    "sequence": 1,
                    "sessionId": "bk-hook",
                    "state": "idle",
                    "stateSource": "provider",
                    "agent": "Claude",
                    "episodeId": "done:5000",
                    "completedAtMs": 5000,
                    "stateSinceMs": 1000,
                    "read": false
                }),
            },
            5_100,
        );
        let key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-hook".into(),
        };
        let item = kernel.items.get(&key).expect("hook completion registered");
        assert_eq!(item.kind, AttentionKind::Completed);
        assert_eq!(item.turn_duration_ms, Some(4_000));
        assert!(matches!(item.status, AttentionStatus::PendingSettle { .. }));
        assert!(effects
            .iter()
            .any(|e| matches!(e, KernelEffect::ScheduleTimer { .. })));

        // Non-done episode or missing completedAtMs does NOT trigger Completed.
        ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                    .to_string(),
                payload: serde_json::json!({
                    "sequence": 2,
                    "sessionId": "bk-plain-idle",
                    "state": "idle",
                    "stateSource": "provider",
                    "agent": "Claude",
                    "episodeId": "prompt:p1",
                    "completedAtMs": 5000,
                    "read": false
                }),
            },
            5_200,
        );
        assert!(!kernel.items.contains_key(&AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-plain-idle".into(),
        }));
    }

    #[test]
    fn settled_sessions_transition_to_settled_and_withdraw_banner_in_delta_and_fleet() {
        let mut kernel = ferryx_notify::AttentionKernel::default();
        let mut session_meta = HashMap::new();
        let key_delta = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-settle-delta".into(),
        };

        // 1. Live active item settled via delta withdraws banner and clears dock badge.
        ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                    .to_string(),
                payload: serde_json::json!({
                    "sequence": 1,
                    "sessionId": "bk-settle-delta",
                    "state": "blocked",
                    "stateSource": "provider",
                    "agent": "Claude",
                    "episodeId": "ep-s1",
                    "kind": "approval",
                    "read": false
                }),
            },
            1_000,
        );
        assert_eq!(kernel.compute_counts().dock_badge, 1);
        assert!(kernel.items.get(&key_delta).unwrap().banner_shown);

        let settle_delta = ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                    .to_string(),
                payload: serde_json::json!({
                    "sequence": 2,
                    "sessionId": "bk-settle-delta",
                    "state": "blocked",
                    "stateSource": "provider",
                    "agent": "Claude",
                    "episodeId": "ep-s1",
                    "kind": "approval",
                    "settledAtMs": 1500,
                    "read": false
                }),
            },
            1_500,
        );
        assert!(settle_delta.iter().any(
            |e| matches!(e, KernelEffect::WithdrawDesktopBanner { key } if key == &key_delta)
        ));
        assert_eq!(
            kernel.items.get(&key_delta).unwrap().status,
            AttentionStatus::Settled
        );
        assert!(!kernel.items.get(&key_delta).unwrap().banner_shown);
        assert_eq!(kernel.compute_counts().dock_badge, 0);

        // Repeated settled delta is strictly idempotent.
        let repeat_delta = ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                    .to_string(),
                payload: serde_json::json!({
                    "sequence": 3,
                    "sessionId": "bk-settle-delta",
                    "state": "blocked",
                    "stateSource": "provider",
                    "agent": "Claude",
                    "episodeId": "ep-s1",
                    "kind": "approval",
                    "settledAtMs": 1500,
                    "read": false
                }),
            },
            1_600,
        );
        assert!(repeat_delta.is_empty());

        // 2. Cold restore of settled session via fleet panel stays Settled with dock_badge 0.
        let fleet_session = serde_json::json!({
            "sessionRef": "mac-2:bk-settle-fleet",
            "state": "blocked",
            "agent": "Codex",
            "episodeId": "ep-s2",
            "settledAtMs": 2000,
            "attention": {
                "axes": {
                    "demand": "question",
                    "activity": "stopped",
                    "completion": "none",
                    "read": "unread",
                    "ownership": "owner"
                }
            }
        });
        let cold_effects =
            ingest_fleet_session(&mut kernel, &mut session_meta, &fleet_session, 2_100);
        assert!(
            !cold_effects
                .iter()
                .any(|e| matches!(e, KernelEffect::SetBadgeAndTray { count } if *count > 0)),
            "atomic cold restore of settled session must never flash dock_badge > 0"
        );
        let key_fleet = AttentionKey::Session {
            host_id: "mac-2".into(),
            backend_session_id: "bk-settle-fleet".into(),
        };
        assert_eq!(
            kernel.items.get(&key_fleet).unwrap().status,
            AttentionStatus::Settled
        );
        assert!(!kernel.items.get(&key_fleet).unwrap().banner_shown);
        assert_eq!(kernel.compute_counts().dock_badge, 0);
        assert!(
            ingest_fleet_session(&mut kernel, &mut session_meta, &fleet_session, 2_200).is_empty()
        );
    }

    #[test]
    fn panel_fallback_and_fleet_session_preserve_bell_and_osc_alerts() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings.osc_notifications = true;
        let mut kernel = ferryx_notify::AttentionKernel::new(settings);
        let mut session_meta = HashMap::new();

        ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL
                    .to_string(),
                payload: serde_json::json!({ "sessionId": "bk-bell" }),
            },
            1_000,
        );
        ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_DESKTOP_NOTIFICATION
                    .to_string(),
                payload: serde_json::json!({
                    "sessionId": "bk-osc",
                    "title": "Build finished",
                    "body": "OK"
                }),
            },
            1_100,
        );
        ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                    .to_string(),
                payload: serde_json::json!({
                    "sequence": 1,
                    "sessionId": "bk-agent",
                    "state": "blocked",
                    "stateSource": "provider",
                    "agent": "Claude",
                    "episodeId": "ep-a",
                    "kind": "approval",
                    "read": false
                }),
            },
            1_200,
        );

        let bell_key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-bell".into(),
        };
        let osc_key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-osc".into(),
        };
        let agent_key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-agent".into(),
        };

        // Empty panel snapshot prunes stale agent items but NEVER deletes Bell / OSC items.
        ingest_panel_snapshot(
            &mut kernel,
            &mut session_meta,
            &serde_json::json!({ "sessions": [] }),
            1_300,
        );
        assert!(!kernel.items.contains_key(&agent_key));
        assert!(kernel.items.contains_key(&bell_key));
        assert!(kernel.items.contains_key(&osc_key));

        // Idle fleet session rows (kind == None) must NOT wipe existing Bell / OSC items.
        ingest_panel_snapshot(
            &mut kernel,
            &mut session_meta,
            &serde_json::json!({
                "sessions": [
                    { "sessionRef": "local:bk-bell", "state": "idle" },
                    { "sessionRef": "local:bk-osc", "state": "idle" }
                ]
            }),
            1_400,
        );
        assert!(kernel.items.contains_key(&bell_key));
        assert!(kernel.items.contains_key(&osc_key));
    }

    fn paired_event(event: &str, extra: serde_json::Value) -> DaemonRemoteEvent {
        let mut payload = serde_json::json!({ "sessionId": "daemon-session:p1" });
        for (key, value) in extra.as_object().unwrap() {
            payload[key] = value.clone();
        }
        DaemonRemoteEvent {
            event: event.to_string(),
            payload,
        }
    }

    fn paired_owner() -> PairedOwner {
        PairedOwner {
            host_id: "omarchy".into(),
            session_id: "owner-1".into(),
        }
    }

    #[test]
    fn a_finished_command_event_raises_one_banner_with_its_outcome() {
        for (payload, title, body) in [
            (
                serde_json::json!({
                    "sessionId": "bk-1", "command": "make test", "exitCode": 0, "durationMs": 125_400
                }),
                "Command finished",
                "2m 5s · make test",
            ),
            (
                serde_json::json!({
                    "sessionId": "bk-1", "command": "", "exitCode": 2, "durationMs": 12_000
                }),
                "Command failed",
                "exit 2 after 12s · Shell command",
            ),
            (
                serde_json::json!({
                    "sessionId": "bk-1", "command": "sync", "exitCode": null, "durationMs": 3_780_000
                }),
                "Command finished",
                "1h 3m · sync",
            ),
        ] {
            let mut kernel = ferryx_notify::AttentionKernel::new(NotificationSettings::default());
            let effects = ingest_daemon_event(
                &mut kernel,
                &mut HashMap::new(),
                "local",
                DaemonRemoteEvent {
                    event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_COMMAND_FINISHED
                        .to_string(),
                    payload,
                },
                1_000,
            );
            let banners: Vec<_> = effects
                .iter()
                .filter_map(|effect| match effect {
                    KernelEffect::ShowDesktopBanner { content, .. } => {
                        Some((content.title.as_str(), content.body.as_str()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(banners, [(title, body)]);
        }
    }

    #[test]
    fn a_paired_panes_alert_is_filed_under_its_owners_session() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings.osc_notifications = true;
        let owner_key = AttentionKey::Session {
            host_id: "omarchy".into(),
            backend_session_id: "owner-1".into(),
        };
        for event in [
            ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL,
            ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_DESKTOP_NOTIFICATION,
            ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_COMMAND_FINISHED,
        ] {
            let alert =
                || paired_event(event, serde_json::json!({ "title": "Build", "body": "OK" }));
            let mut kernel = ferryx_notify::AttentionKernel::new(settings.clone());
            let mut session_meta = HashMap::new();
            ingest_paired_pane_event(
                &mut kernel,
                &mut session_meta,
                alert(),
                &paired_owner(),
                1_000,
            );
            assert_eq!(kernel.items.keys().collect::<Vec<_>>(), [&owner_key]);

            // The pane the user is looking at is reported by its owner's id and raises nothing.
            let mut watched = ferryx_notify::AttentionKernel::new(settings.clone());
            watched.presence.set_focus("main", true, 1_000);
            watched.presence.observe(
                "main",
                "worktrees".into(),
                Some("omarchy:owner-1".into()),
                Some(1_000),
            );
            ingest_paired_pane_event(
                &mut watched,
                &mut HashMap::new(),
                alert(),
                &paired_owner(),
                1_100,
            );
            assert!(watched.items.is_empty(), "{event}");
        }
    }

    #[test]
    fn a_paired_panes_proxy_does_not_override_what_its_owner_reported() {
        let mut kernel = ferryx_notify::AttentionKernel::new(NotificationSettings::default());
        let mut session_meta = HashMap::new();
        let question = serde_json::json!({
            "sessionRef": "omarchy:owner-1",
            "state": "blocked",
            "agent": "Claude",
            "episodeId": "ep-owner"
        });
        ingest_fleet_session(&mut kernel, &mut session_meta, &question, 1_000);
        for event in [
            paired_event(
                ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA,
                serde_json::json!({
                    "sequence": 1,
                    "state": "working",
                    "stateSource": "provider",
                    "read": false
                }),
            ),
            paired_event(
                ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED,
                serde_json::json!({}),
            ),
        ] {
            ingest_paired_pane_event(
                &mut kernel,
                &mut session_meta,
                event,
                &paired_owner(),
                1_100,
            );
            let item = kernel.items.values().next().expect("the owner's question");
            assert_eq!(item.kind, AttentionKind::Question);
            assert_eq!(item.episode_id.as_deref(), Some("ep-owner"));
        }
    }

    fn numbered_bell(number: u64) -> DaemonRemoteEvent {
        paired_event(
            ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL,
            serde_json::json!({ "number": number }),
        )
    }

    #[test]
    fn alerts_of_a_proxy_being_looked_up_are_filed_in_order_under_its_owner() {
        let mut owners = PairedOwners::default();
        let RoutedEvent::Held(Some(proxy_id)) = owners.route(numbered_bell(1), true) else {
            panic!("the first alert starts a lookup");
        };
        assert_eq!(proxy_id, "daemon-session:p1");
        assert!(matches!(
            owners.route(numbered_bell(2), true),
            RoutedEvent::Held(None)
        ));
        let mut local_bell = numbered_bell(3);
        local_bell.payload["sessionId"] = "local-1".into();
        assert!(matches!(
            owners.route(local_bell, true),
            RoutedEvent::File(_, None)
        ));

        let settled = owners.settle(&proxy_id, OwnerLookup::Found(paired_owner()));
        assert_eq!(settled.owner, Some(paired_owner()));
        let numbers: Vec<_> = settled
            .held
            .iter()
            .map(|event| &event.payload["number"])
            .collect();
        assert_eq!(numbers, [1_u64, 2]);
        assert!(matches!(
            owners.route(numbered_bell(4), false),
            RoutedEvent::File(_, Some(owner)) if owner == paired_owner()
        ));
    }

    #[test]
    fn a_proxy_whose_lookup_went_unanswered_waits_for_one_retry() {
        let mut owners = PairedOwners::default();
        let RoutedEvent::Held(Some(proxy_id)) = owners.route(numbered_bell(1), true) else {
            panic!("the first alert starts a lookup");
        };
        let settled = owners.settle(&proxy_id, OwnerLookup::Unanswered);
        assert_eq!((settled.held.len(), settled.owner), (1, None));
        assert!(settled.retry);
        assert!(matches!(
            owners.route(numbered_bell(2), true),
            RoutedEvent::File(_, None)
        ));
        // A click that asks too does not start a second one.
        assert!(!owners.settle(&proxy_id, OwnerLookup::Unanswered).retry);
        owners.settle(&proxy_id, OwnerLookup::Found(paired_owner()));
        assert!(!owners.settle(&proxy_id, OwnerLookup::Unanswered).retry);
        assert!(matches!(
            owners.route(numbered_bell(3), true),
            RoutedEvent::File(_, Some(_))
        ));
    }

    #[test]
    fn an_alert_filed_under_the_proxy_follows_the_pane_once_its_owner_is_known() {
        let delta = |state: &str| {
            paired_event(
                ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA,
                serde_json::json!({
                    "sequence": 1,
                    "state": state,
                    "stateSource": "provider",
                    "episodeId": "ep-1",
                    "read": false
                }),
            )
        };
        let owner_key = AttentionKey::Session {
            host_id: "omarchy".into(),
            backend_session_id: "owner-1".into(),
        };
        // The user looked at the pane after the alert or not; its owner reports itself or not.
        for (seen, reported_by_owner) in [(false, false), (true, false), (false, true)] {
            let mut kernel = ferryx_notify::AttentionKernel::new(NotificationSettings::default());
            let mut session_meta = HashMap::new();
            let mut owners = PairedOwners::default();
            owners.settle("daemon-session:p1", OwnerLookup::Unanswered);
            ingest_routed_event(
                &mut kernel,
                &mut session_meta,
                delta("blocked"),
                None,
                1_000,
            );
            assert_eq!(kernel.items.len(), 1);
            if seen {
                owners.note_seen(Some("omarchy:owner-1".into()), 1_500);
            }
            if reported_by_owner {
                let working = serde_json::json!({
                    "sessionRef": "omarchy:owner-1",
                    "state": "working"
                });
                ingest_fleet_session(&mut kernel, &mut session_meta, &working, 1_600);
            }
            ingest_paired_owner(
                &mut kernel,
                &mut session_meta,
                &mut owners,
                "daemon-session:p1",
                OwnerLookup::Found(paired_owner()),
                2_000,
                &mut Vec::new(),
            );
            if reported_by_owner {
                assert!(kernel.items.is_empty());
                continue;
            }
            assert_eq!(kernel.items.keys().collect::<Vec<_>>(), [&owner_key]);
            let status = &kernel.items[&owner_key].status;
            assert_eq!(*status == AttentionStatus::Acknowledged, seen);

            let RoutedEvent::File(event, Some(owner)) = owners.route(delta("working"), true) else {
                panic!("the owner is known");
            };
            ingest_routed_event(&mut kernel, &mut session_meta, event, Some(&owner), 2_100);
            assert!(kernel.items.is_empty());
        }
    }

    #[test]
    fn a_click_names_the_newest_proxy_a_window_owns() {
        let mut owners = PairedOwners::default();
        for proxy_id in ["daemon-session:old", "daemon-session:new"] {
            owners.settle(proxy_id, OwnerLookup::Found(paired_owner()));
        }
        let click = |host_id: &str| NavigationTarget::Session {
            host_id: host_id.into(),
            backend_session_id: "owner-1".into(),
            workspace_hint: None,
        };
        let omarchy = click("omarchy");
        assert_eq!(
            owners.proxy_id_of(&omarchy, |_| true),
            Some("daemon-session:new")
        );
        assert_eq!(
            owners.proxy_id_of(&omarchy, |id| id == "daemon-session:old"),
            Some("daemon-session:old")
        );
        assert_eq!(owners.proxy_id_of(&omarchy, |_| false), None);
        assert_eq!(owners.proxy_id_of(&click("local"), |_| true), None);
        let relay_host = "https://relay.ferryx.dev/host/abc-123";
        let relay_owner = PairedOwner {
            host_id: relay_host.into(),
            session_id: "sess-1".into(),
        };
        owners.settle("daemon-session:relay", OwnerLookup::Found(relay_owner));
        let relay_decision = NavigationTarget::SupervisorDecision {
            session_ref: format!("{relay_host}:sess-1"),
            prompt_id: "prompt-2".into(),
        };
        assert_eq!(
            owners.proxy_id_of(&relay_decision, |_| true),
            Some("daemon-session:relay")
        );
        let decision = NavigationTarget::SupervisorDecision {
            session_ref: "omarchy:owner-1".into(),
            prompt_id: "prompt-1".into(),
        };
        assert_eq!(
            owners.proxy_id_of(&decision, |_| true),
            Some("daemon-session:new")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_that_does_not_answer_holds_no_other_alert() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        // Connections are queued by the listener and never answered.
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let settings_path = dir.path().join("notification-settings.json");
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings_store::save_settings_to_path(&settings_path, &settings).unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            Some(settings_path),
            None,
        );
        // The loop is running once it answers, so the lookup's clock starts with the alert.
        actor.get_snapshot().await;

        actor.ingest_remote_event(numbered_bell(1));
        let mut local = numbered_bell(2);
        local.payload["sessionId"] = "local-1".into();
        actor.ingest_remote_event(local);
        let snapshot = actor.get_snapshot().await;
        let keys: Vec<_> = snapshot.items.iter().map(|item| &item.key).collect();
        let local_key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "local-1".into(),
        };
        assert_eq!(keys, [&local_key]);
    }

    #[test]
    fn relay_url_session_refs_parse_cleanly_across_panel_click_and_removal() {
        let relay_host = "https://relay.ferryx.dev/host/abc-123";
        let relay_ref = format!("{relay_host}:sess-1");
        let mut kernel = ferryx_notify::AttentionKernel::default();
        let mut session_meta = HashMap::new();

        let session_json = serde_json::json!({
            "sessionRef": relay_ref,
            "state": "blocked",
            "agent": "Claude",
            "workspaceId": "ws-relay",
            "episodeId": "ep-r1",
            "attention": {
                "axes": {
                    "demand": "approval",
                    "activity": "stopped",
                    "completion": "none",
                    "read": "unread",
                    "ownership": "owner"
                }
            }
        });
        assert_eq!(
            parse_session_ref_key(&session_json),
            Some((relay_host.to_string(), "sess-1".to_string()))
        );

        ingest_fleet_session(&mut kernel, &mut session_meta, &session_json, 1_000);
        let expected_key = AttentionKey::Session {
            host_id: relay_host.into(),
            backend_session_id: "sess-1".into(),
        };
        assert!(kernel.items.contains_key(&expected_key));
        assert_eq!(
            attention_key_for_navigation(
                &NavigationTarget::SupervisorDecision {
                    session_ref: relay_ref.clone(),
                    prompt_id: "p1".into(),
                },
                &kernel,
            ),
            Some(expected_key.clone())
        );

        ingest_supervisor_panel_frame(
            &mut kernel,
            &mut session_meta,
            &serde_json::json!({
                "type": "panel.sessionRemoved",
                "sessionRef": relay_ref,
            }),
            1_100,
        );
        assert!(!kernel.items.contains_key(&expected_key));
        assert!(!session_meta.contains_key(&(relay_host.to_string(), "sess-1".to_string())));
    }

    #[test]
    fn session_meta_is_host_scoped_and_preserves_reported_by_owner_on_paired_bell_close() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        let mut kernel = ferryx_notify::AttentionKernel::new(settings);
        let mut session_meta = HashMap::new();

        // 1. Remote fleet session sharing bare session_id `"shared-1"` must NEVER hijack local events.
        ingest_fleet_session(
            &mut kernel,
            &mut session_meta,
            &serde_json::json!({
                "sessionRef": "omarchy:shared-1",
                "state": "idle",
                "agent": "Codex",
                "workspaceId": "ws-remote"
            }),
            1_000,
        );
        ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL
                    .to_string(),
                payload: serde_json::json!({ "sessionId": "shared-1" }),
            },
            1_100,
        );
        let local_key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "shared-1".into(),
        };
        assert!(
            kernel.items.contains_key(&local_key),
            "local bell must be filed under local:shared-1, not hijacked to omarchy"
        );

        // 2. Paired pane Bell removed when local tab closes removes ONLY the Bell item while
        // preserving `reported_by_owner` on `session_meta[(omarchy, owner-1)]`.
        ingest_fleet_session(
            &mut kernel,
            &mut session_meta,
            &serde_json::json!({
                "sessionRef": "omarchy:owner-1",
                "state": "idle",
                "agent": "Claude"
            }),
            1_200,
        );
        let owner_key = AttentionKey::Session {
            host_id: "omarchy".into(),
            backend_session_id: "owner-1".into(),
        };
        ingest_paired_pane_event(
            &mut kernel,
            &mut session_meta,
            paired_event(
                ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL,
                serde_json::json!({}),
            ),
            &paired_owner(),
            1_300,
        );
        assert_eq!(
            kernel.items.get(&owner_key).unwrap().kind,
            AttentionKind::Bell
        );

        ingest_paired_pane_event(
            &mut kernel,
            &mut session_meta,
            paired_event(
                ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED,
                serde_json::json!({}),
            ),
            &paired_owner(),
            1_400,
        );
        assert!(!kernel.items.contains_key(&owner_key));
        assert!(
            session_meta
                .get(&("omarchy".to_string(), "owner-1".to_string()))
                .is_some_and(|m| m.reported_by_owner),
            "paired Bell close must preserve reported_by_owner in session_meta"
        );

        // Because reported_by_owner was preserved, a subsequent proxy delta must stay ignored.
        ingest_paired_pane_event(
            &mut kernel,
            &mut session_meta,
            paired_event(
                ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA,
                serde_json::json!({
                    "sequence": 1,
                    "state": "blocked",
                    "stateSource": "provider",
                    "episodeId": "ep-proxy",
                    "kind": "approval",
                    "read": false
                }),
            ),
            &paired_owner(),
            1_500,
        );
        assert!(!kernel.items.contains_key(&owner_key));
    }

    #[test]
    fn supervisor_owned_local_deltas_never_flash_banner_and_forward_turn_duration() {
        let mut kernel = ferryx_notify::AttentionKernel::default();
        let mut session_meta = HashMap::new();

        // 1. Direct `supervisorOwned: true` on local delta suppresses immediately.
        let eff1 = ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                    .to_string(),
                payload: serde_json::json!({
                    "sequence": 1,
                    "sessionId": "bk-sup-flag",
                    "state": "blocked",
                    "stateSource": "provider",
                    "agent": "Claude",
                    "episodeId": "ep-sup-1",
                    "kind": "approval",
                    "read": false,
                    "supervisorOwned": true
                }),
            },
            1_000,
        );
        assert_eq!(kernel.compute_counts().dock_badge, 0);
        assert!(!eff1
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { .. })));

        // 2. Cached `supervisor_owned: true` from `panel.session` suppresses subsequent delta
        // even when delta omits `supervisorOwned`.
        ingest_fleet_session(
            &mut kernel,
            &mut session_meta,
            &serde_json::json!({
                "sessionRef": "local:bk-sup-cached",
                "state": "working",
                "agent": "Claude",
                "attention": { "axes": { "ownership": "supervisor" } }
            }),
            1_100,
        );
        let eff2 = ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                    .to_string(),
                payload: serde_json::json!({
                    "sequence": 2,
                    "sessionId": "bk-sup-cached",
                    "state": "blocked",
                    "stateSource": "provider",
                    "agent": "Claude",
                    "episodeId": "ep-sup-2",
                    "kind": "approval",
                    "read": false
                }),
            },
            1_200,
        );
        assert_eq!(kernel.compute_counts().dock_badge, 0);
        assert!(!eff2
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { .. })));

        // 3. Explicit `turnDurationMs` on delta populates `item.turn_duration_ms`.
        ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            "local",
            DaemonRemoteEvent {
                event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                    .to_string(),
                payload: serde_json::json!({
                    "sequence": 3,
                    "sessionId": "bk-dur",
                    "state": "idle",
                    "stateSource": "provider",
                    "agent": "Codex",
                    "episodeId": "done:9000",
                    "outcome": "done",
                    "turnDurationMs": 75_000,
                    "read": false
                }),
            },
            2_000,
        );
        let dur_key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-dur".into(),
        };
        assert_eq!(
            kernel.items.get(&dur_key).unwrap().turn_duration_ms,
            Some(75_000)
        );
    }

    #[tokio::test]
    async fn monotonic_wall_clock_advances_across_backward_wall_steps_and_clamps_observe() {
        let base_instant = Instant::now();
        let mut clock = MonotonicWallClock::from_anchor(1_000_000, base_instant);
        // Wall clock steps backwards by 60s while monotonic Instant advances 500ms, then 2500ms.
        let t1 = clock.sample(940_000, base_instant + Duration::from_millis(500));
        assert_eq!(t1, 1_000_500);
        let t2 = clock.sample(942_000, base_instant + Duration::from_millis(2_500));
        assert_eq!(t2, 1_002_500);
        assert!(t2 > t1, "backward NTP step must not freeze monotonic clock");
        // Wall clock catches up ahead of monotonic -> re-anchors cleanly.
        let t3 = clock.sample(1_010_000, base_instant + Duration::from_millis(3_000));
        assert_eq!(t3, 1_010_000);
        let t4 = clock.sample(1_009_000, base_instant + Duration::from_millis(3_400));
        assert_eq!(t4, 1_010_400);

        let (_app, actor, _dir) = test_actor();
        actor.observe_window_focus("main", true);
        let before = unix_now_ms();
        actor
            .observe(
                "main".into(),
                "worktrees".into(),
                Some("local:s-clamp".into()),
                Some(u64::MAX),
            )
            .await;
        let after = unix_now_ms();
        let diag = actor.get_diagnostics().await;
        let win = diag.presence.get("main").expect("main presence recorded");
        assert!(
            win.last_human_input_ms <= after.max(before) + 1_000,
            "future interacted_at_ms must be clamped to actor now_ms, got {}",
            win.last_human_input_ms
        );
    }

    #[tokio::test]
    async fn mcp_click_acks_only_system_mcp_and_checked_submit_is_honest() {
        let (app, actor, _dir) = test_actor();
        let main = app.get_webview_window("main").unwrap();
        let (nav_tx, nav_rx) = std::sync::mpsc::channel();
        main.listen(TEST_ATTENTION_NAVIGATE_EVENT, move |ev| {
            let _ = nav_tx.send(ev.payload().to_string());
        });

        // Active agent prompt on local:bk-1.
        actor.ingest_remote_event(DaemonRemoteEvent {
            event: ferryx_daemon_client::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                .to_string(),
            payload: serde_json::json!({
                "sequence": 1,
                "sessionId": "bk-1",
                "state": "blocked",
                "stateSource": "provider",
                "agent": "Claude",
                "episodeId": "ep-1",
                "kind": "approval",
                "read": false
            }),
        });
        assert_eq!(actor.get_snapshot().await.counts.dock_badge, 1);

        let target = NavigationTarget::Session {
            host_id: "local".into(),
            backend_session_id: "bk-1".into(),
            workspace_hint: Some("ws-1".into()),
        };
        assert!(
            actor
                .submit_system_notice_checked(
                    SystemNoticeKind::Mcp,
                    "mcp-1".into(),
                    "Build ok".into(),
                    "Done".into(),
                    Some(target.clone()),
                )
                .await
        );
        let mcp_key = AttentionKey::System {
            kind: SystemNoticeKind::Mcp,
            id: "mcp-1".into(),
        };
        actor.handle_os_click(NotificationActivation::new(
            target.clone(),
            Some(mcp_key.clone()),
        ));
        let delivered: NavigationTarget =
            serde_json::from_str(&nav_rx.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap();
        assert_eq!(delivered, target);

        let snap = actor.get_snapshot().await;
        assert_eq!(snap.counts.dock_badge, 1);
        assert!(snap.items.iter().any(|i| {
            i.key
                == AttentionKey::Session {
                    host_id: "local".into(),
                    backend_session_id: "bk-1".into(),
                }
        }));
        assert!(!snap.items.iter().any(|i| i.key == mcp_key));

        // Disabled or privacy_silence returns submitted == false.
        let mut settings = actor.get_settings().await;
        settings.enabled = false;
        actor.set_settings(settings.clone()).await.unwrap();
        assert!(
            !actor
                .submit_system_notice_checked(
                    SystemNoticeKind::Mcp,
                    "mcp-disabled".into(),
                    "No".into(),
                    "".into(),
                    None,
                )
                .await
        );
        settings.enabled = true;
        settings.privacy_silence = true;
        actor.set_settings(settings).await.unwrap();
        assert!(
            !actor
                .submit_system_notice_checked(
                    SystemNoticeKind::Mcp,
                    "mcp-silenced".into(),
                    "No".into(),
                    "".into(),
                    None,
                )
                .await
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_forward_prompt_response_sends_choice_via_answer_or_send_then_ack() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        for has_prompt in [true, false] {
            let dir = tempfile::TempDir::new().unwrap();
            let socket = dir.path().join("daemon.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();

            let ops = Arc::new(Mutex::new(Vec::<(Option<String>, AgentControlOp)>::new()));
            let ops_server = Arc::clone(&ops);
            let server_task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let ops = Arc::clone(&ops_server);
                    tokio::spawn(async move {
                        let (reader, mut writer) = stream.into_split();
                        let mut lines = BufReader::new(reader).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let Ok(req) = serde_json::from_str::<DaemonRequest>(&line) else {
                                break;
                            };
                            let resp = match req {
                                DaemonRequest::Handshake { .. } => serde_json::json!({
                                    "type": "handshakeOk",
                                    "version": ferryx_daemon_client::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                                    "pid": 1,
                                    "epoch": 1,
                                    "capabilities": [
                                        ferryx_daemon_client::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1
                                    ]
                                })
                                .to_string(),
                                DaemonRequest::AgentControl {
                                    request, host_id, ..
                                } => {
                                    let is_read = matches!(request, AgentControlOp::Read { .. });
                                    ops.lock().push((host_id, request));
                                    let result = if is_read && has_prompt {
                                        serde_json::json!({
                                            "session": {
                                                "sessionId": "sess-1",
                                                "screenRevision": "rev-7",
                                                "pending": {
                                                    "id": "prompt-9",
                                                    "options": [
                                                        { "label": "Deny" },
                                                        { "label": "Allow" }
                                                    ]
                                                }
                                            }
                                        })
                                    } else if is_read {
                                        serde_json::json!({
                                            "session": {
                                                "sessionId": "sess-1",
                                                "pending": null
                                            }
                                        })
                                    } else {
                                        serde_json::json!({ "ok": true })
                                    };
                                    serde_json::to_string(&DaemonResponse::AgentControlOk {
                                        result,
                                    })
                                    .unwrap()
                                }
                                _ => break,
                            };
                            if writer
                                .write_all(format!("{resp}\n").as_bytes())
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    });
                }
            });

            let client = DaemonClient::new_with_socket(socket);
            let relay_ref = "https://relay.ferryx.dev/host/abc-123:sess-1";
            forward_prompt_response(&client, relay_ref, "prompt:prompt-9", "Allow").await;

            let recorded = ops.lock().clone();
            // A settled prompt is only acknowledged: its label must never reach the agent as text.
            assert_eq!(
                recorded.len(),
                if has_prompt { 3 } else { 2 },
                "expected Read, Answer only for a pending prompt, Ack: {recorded:?}"
            );
            assert_eq!(
                recorded[0].0.as_deref(),
                Some("https://relay.ferryx.dev/host/abc-123")
            );
            assert!(matches!(
                recorded[0].1,
                AgentControlOp::Read { ref session_id } if session_id == "sess-1"
            ));
            if has_prompt {
                match &recorded[1].1 {
                    AgentControlOp::Answer {
                        session_id,
                        prompt_id,
                        screen_revision,
                        answer,
                        ..
                    } => {
                        assert_eq!(session_id, "sess-1");
                        assert_eq!(prompt_id, "prompt-9");
                        assert_eq!(screen_revision, "rev-7");
                        assert_eq!(answer.option_index, Some(1));
                    }
                    other => panic!("expected Answer, got {other:?}"),
                }
            }
            assert!(matches!(
                recorded.last().unwrap().1,
                AgentControlOp::Acknowledge {
                    ref session_id,
                    ref expected_episode,
                } if session_id == "sess-1" && expected_episode.as_deref() == Some("prompt:prompt-9")
            ));

            server_task.abort();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cold_paired_click_resolves_window_registry_proxy_and_cleans_local_fallback() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let Ok(req) = serde_json::from_str::<DaemonRequest>(&line) else {
                            break;
                        };
                        let resp = match req {
                            DaemonRequest::Handshake { .. } => serde_json::json!({
                                "type": "handshakeOk",
                                "version": ferryx_daemon_client::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                                "pid": 1,
                                "epoch": 1,
                                "capabilities": [
                                    ferryx_daemon_client::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1,
                                    "pairedHostInventoryV1"
                                ]
                            })
                            .to_string(),
                            DaemonRequest::GetCapabilities => {
                                serde_json::to_string(&DaemonResponse::CapabilitiesOk {
                                    capabilities: vec![
                                        ferryx_daemon_client::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1
                                            .to_string(),
                                        "pairedHostInventoryV1".to_string(),
                                    ],
                                })
                                .unwrap()
                            }
                            DaemonRequest::UpdateDesktopPresence { .. } => {
                                serde_json::to_string(&DaemonResponse::UpdateDesktopPresenceOk)
                                    .unwrap()
                            }
                            DaemonRequest::AgentControl { .. } => {
                                serde_json::to_string(&DaemonResponse::AgentControlOk {
                                    result: serde_json::json!({ "ok": true }),
                                })
                                .unwrap()
                            }
                            DaemonRequest::PairedTerminalDescriptor { session_id } => {
                                let descriptor = if session_id == "daemon-session:p-cold" {
                                    Some(ferryx_daemon_client::terminal::paired_daemon::Descriptor {
                                        host_id: "omarchy".into(),
                                        generation: ferryx_foundation::scoped_contracts::Epoch(1),
                                        target:
                                            ferryx_daemon_client::remote::machine_protocol::RemoteTerminalTarget {
                                                machine_id: "m-1".into(),
                                                daemon_epoch: ferryx_foundation::scoped_contracts::Epoch(1),
                                                session_id: "owner-cold".into(),
                                            },
                                        after_sequence: None,
                                    })
                                } else {
                                    None
                                };
                                serde_json::to_string(&DaemonResponse::PairedTerminalDescriptorOk {
                                    descriptor,
                                })
                                .unwrap()
                            }
                            _ => break,
                        };
                        if writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        let app = tauri::test::mock_builder()
            .manage(TestOwners::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let _main = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .unwrap();
        let secondary =
            tauri::WebviewWindowBuilder::new(&app, "ws-2", tauri::WebviewUrl::default())
                .build()
                .unwrap();
        app.state::<TestOwners>()
            .0
            .lock()
            .insert("daemon-session:p-cold".into(), "ws-2".into());

        let (nav_tx, mut nav_rx) = tokio::sync::mpsc::unbounded_channel();
        secondary.listen(TEST_ATTENTION_NAVIGATE_EVENT, move |ev| {
            let _ = nav_tx.send(ev.payload().to_string());
        });

        let activations = Arc::new(NotificationActivations::new());
        let client = Arc::new(DaemonClient::new_with_socket(socket));
        let actor = DesktopNotificationActor::start_with_hooks(
            app.handle().clone(),
            Some(client),
            activations,
            Some(dir.path().join("notification-settings.json")),
            Some(dir.path().join("notification-diagnostics.json")),
            Arc::new(TestWindowRouter),
            Arc::new(NoopRemotePresenceHook),
        );

        // Owner reports alert directly before any local proxy event arrived (cold paired_owners).
        actor.ingest_panel_fallback(serde_json::json!({
            "sessions": [{
                "sessionRef": "omarchy:owner-cold",
                "state": "blocked",
                "agent": "Claude",
                "episodeId": "ep-owner-cold",
                "attention": {
                    "axes": {
                        "demand": "approval",
                        "activity": "stopped",
                        "completion": "none",
                        "read": "unread",
                        "ownership": "owner"
                    }
                }
            }]
        }));
        assert_eq!(actor.get_snapshot().await.counts.dock_badge, 1);

        // Seed a transient fallback item under `local:daemon-session:p-cold` AFTER the panel
        // snapshot so the owner's answer (not panel pruning) must be what removes it.
        actor
            .submit_input(AttentionInput::SessionState {
                key: AttentionKey::Session {
                    host_id: "local".into(),
                    backend_session_id: "daemon-session:p-cold".into(),
                },
                episode_id: Some("ep-transient".into()),
                kind: Some(AttentionKind::Approval),
                title: "Transient".into(),
                body: "Fallback".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            })
            .await;
        assert_eq!(actor.get_snapshot().await.counts.dock_badge, 2);

        // Click arrives for `omarchy:owner-cold`: cold lookup resolves `daemon-session:p-cold`
        // via WindowRegistry, routes navigation to `ws-2`, AND cleans up `local:daemon-session:p-cold`.
        let click_target = NavigationTarget::Session {
            host_id: "omarchy".into(),
            backend_session_id: "owner-cold".into(),
            workspace_hint: None,
        };
        let (snapshot_tx, mut snapshot_rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(ATTENTION_SNAPSHOT_UPDATED_EVENT, move |ev| {
            let _ = snapshot_tx.send(ev.payload().to_string());
        });
        actor.handle_os_click(click_target.clone());

        let raw_payload = tokio::time::timeout(Duration::from_secs(3), nav_rx.recv())
            .await
            .expect("ws-2 receives attention_navigate on cold paired click")
            .expect("attention_navigate channel remains open");
        let delivered: NavigationTarget = serde_json::from_str(&raw_payload).unwrap();
        assert_eq!(delivered, click_target);

        // The resolved owner removes the transient item, and the actor publishes that snapshot.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let raw = snapshot_rx.recv().await.expect("snapshot channel open");
                let snapshot: AttentionSnapshot = serde_json::from_str(&raw).unwrap();
                if snapshot.counts.dock_badge == 0 && snapshot.items.is_empty() {
                    break;
                }
            }
        })
        .await
        .expect("transient local:daemon-session:p-cold item is removed when its owner resolves");

        drop(actor);
        server_task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resync_presence_propagates_privacy_silence_and_detects_modern_vs_legacy_daemon() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        for legacy in [false, true] {
            let dir = tempfile::TempDir::new().unwrap();
            let socket = dir.path().join("daemon.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();

            let settings_path = dir.path().join("notification-settings.json");
            let mut initial = NotificationSettings::default();
            initial.privacy_silence = true;
            settings_store::save_settings_to_path(&settings_path, &initial).unwrap();

            let seen_updates = Arc::new(Mutex::new(Vec::<DesktopPresenceUpdate>::new()));
            let seen_updates_server = Arc::clone(&seen_updates);
            let server_task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let seen = Arc::clone(&seen_updates_server);
                    tokio::spawn(async move {
                        let (reader, mut writer) = stream.into_split();
                        let mut lines = BufReader::new(reader).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let Ok(req) = serde_json::from_str::<DaemonRequest>(&line) else {
                                break;
                            };
                            let resp = match req {
                                DaemonRequest::Handshake { .. } => {
                                    serde_json::json!({
                                        "type": "handshakeOk",
                                        "version": ferryx_daemon_client::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                                        "pid": 1,
                                        "epoch": 1,
                                        "capabilities": [
                                            ferryx_daemon_client::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1
                                        ]
                                    })
                                    .to_string()
                                }
                                DaemonRequest::UpdateDesktopPresence { presence } => {
                                    seen.lock().push(presence);
                                    if legacy {
                                        r#"{"type":"error","message":"Malformed request"}"#
                                            .to_string()
                                    } else {
                                        serde_json::to_string(
                                            &ferryx_daemon_client::daemon::protocol::DaemonResponse::UpdateDesktopPresenceOk,
                                        )
                                        .unwrap()
                                    }
                                }
                                DaemonRequest::RemoteSetWindowFocused { .. } => {
                                    serde_json::to_string(
                                        &ferryx_daemon_client::daemon::protocol::DaemonResponse::RemoteSetWindowFocusedOk,
                                    )
                                    .unwrap()
                                }
                                _ => break,
                            };
                            if writer
                                .write_all(format!("{resp}\n").as_bytes())
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    });
                }
            });

            let app = tauri::test::mock_builder()
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let activations = Arc::new(NotificationActivations::new());
            let client = Arc::new(DaemonClient::<RegisteredLifecycle>::new_with_socket(socket));
            let actor = DesktopNotificationActor::start_with_paths(
                app.handle().clone(),
                Some(client),
                activations,
                Some(settings_path),
                Some(dir.path().join("notification-diagnostics.json")),
            );

            let is_modern = tokio::time::timeout(Duration::from_secs(5), actor.resync_presence())
                .await
                .expect("resync_presence must complete");
            assert_eq!(is_modern, !legacy);
            let updates = seen_updates.lock().clone();
            assert!(!updates.is_empty());
            assert!(updates.iter().all(|u| u.privacy_silence));

            drop(actor);
            server_task.abort();
        }
    }

    #[tokio::test]
    async fn actor_get_diagnostics_flushes_immediately_during_burst() {
        let (_app, actor, dir) = test_actor();
        for i in 0..20 {
            actor
                .submit_mail_alert(
                    "acct-burst".into(),
                    format!("msg-{i}"),
                    format!("Subject {i}"),
                    "Body".into(),
                    None,
                )
                .await;
        }
        let diag = actor.get_diagnostics().await;
        assert!(diag.revision >= 20);
        let diagnostics_file = dir.path().join("notification-diagnostics.json");
        tokio::time::timeout(Duration::from_millis(1_000), async {
            while !diagnostics_file.is_file() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect(
            "GetDiagnostics must flush diagnostics file immediately without waiting for debounce",
        );
        let raw = std::fs::read_to_string(&diagnostics_file).unwrap();
        let persisted: NotificationDiagnostics = serde_json::from_str(&raw).unwrap();
        assert!(persisted.revision >= 20);
    }
}
