//! `src-tauri` adapter around [`ferryx_desktop_notify::notification::DesktopNotificationActor`]
//! wiring the app's `WindowRegistry`, `AttentionNavigationQueue`, `RemoteGatewayManager`, and
//! `ServerLifecycle`-backed `DaemonClient`.

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;

use ferryx_daemon_client::daemon::client::RegisteredLifecycle;
use ferryx_desktop_notify::notification::actor::{
    DesktopNotificationActor as InnerDesktopNotificationActor, NotificationWindowRouter,
    RemotePresenceHook,
};
use ferryx_notify::NavigationTarget;
use tauri::{AppHandle, Manager, Runtime};

use super::activation::NotificationActivations;
use super::settings_store;
use crate::daemon::client::{ensure_server_lifecycle_registered, DaemonClient};
use crate::window_registry;

pub use ferryx_desktop_notify::notification::actor::{
    BrowserApprovalAlert, ATTENTION_SNAPSHOT_UPDATED_EVENT, NOTIFICATION_SETTINGS_CHANGED_EVENT,
};

struct TauriNotificationWindowRouter;

impl<R: Runtime> NotificationWindowRouter<R> for TauriNotificationWindowRouter {
    fn dispatch_attention_navigation(
        &self,
        app: &AppHandle<R>,
        target: NavigationTarget,
        pane_session_id: Option<&str>,
    ) -> Option<String> {
        window_registry::dispatch_attention_navigation(app, target, pane_session_id)
    }

    fn owned_sessions(&self, app: &AppHandle<R>) -> Vec<String> {
        app.try_state::<window_registry::WindowRegistry>()
            .map(|registry| registry.owned_sessions())
            .unwrap_or_default()
    }
}

struct TauriRemotePresenceHook;

/// How long after a lookup the daemon did not answer the next one starts.
const PAIRED_OWNER_RETRY: Duration = Duration::from_secs(30);

/// The session a paired pane's proxy id (`daemon-session:<hash>`) stands for, as the machine that
/// runs it names it. The UI and the paired host's own reports use this id, never the proxy's.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PairedOwner {
    host_id: String,
    session_id: String,
}

impl From<&crate::terminal::paired_daemon::Descriptor> for PairedOwner {
    fn from(descriptor: &crate::terminal::paired_daemon::Descriptor) -> Self {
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
            .filter(|id| crate::terminal::paired_runtime::Runtime::owns(id))
            .map(str::to_string);
        let Some(proxy_id) = proxy_id else {
            return RoutedEvent::File(event, None);
        };
        if let Some(owner) = self.known_owner(&proxy_id) {
            return RoutedEvent::File(event, Some(owner.clone()));
        }
        if let Some(held) = self.held.get_mut(&proxy_id) {
            held.push(event);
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

    /// The panes of `registry`'s windows that may be the one of `target`: a paired host runs it,
    /// no window is known to have it, and these proxy ids have no known owner yet.
    fn unknown_panes_for(
        &self,
        target: &NavigationTarget,
        registry: &window_registry::WindowRegistry,
    ) -> Vec<String> {
        let has_window = |session_id: &str| registry.owner(session_id).is_some();
        let Some((host_id, session_id)) = session_of_target(target) else {
            return Vec::new();
        };
        if host_id == "local"
            || has_window(session_id)
            || self.proxy_id_of(target, has_window).is_some()
        {
            return Vec::new();
        }
        let mut unknown = registry.owned_sessions();
        unknown.retain(|id| {
            crate::terminal::paired_runtime::Runtime::owns(id) && self.known_owner(id).is_none()
        });
        unknown
    }
}

/// The host and session a click on `target` opens.
fn session_of_target(target: &NavigationTarget) -> Option<(&str, &str)> {
    match target {
        NavigationTarget::Session {
            host_id,
            backend_session_id,
            ..
        } => Some((host_id.as_str(), backend_session_id.as_str())),
        NavigationTarget::SupervisorDecision { session_ref, .. } => session_ref.split_once(':'),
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
    SyncBrowserApprovals(Vec<BrowserApprovalAlert>),
    HandleOsClick(NavigationTarget),
    /// A window shows this paired pane; its owner, when the caller knows it.
    PairedPaneShown(String, Option<PairedOwner>),
    IngestRemoteEvent(DaemonRemoteEvent),
    IngestPanelFallback(serde_json::Value),
    ResyncPresence {
        reply: Option<oneshot::Sender<bool>>,
    },
    ProbeDelivery {
        send_test: bool,
        sound: NotificationSound,
        reply: oneshot::Sender<NotificationProbeResult>,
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
pub struct DesktopNotificationActor(pub InnerDesktopNotificationActor);

impl Deref for DesktopNotificationActor {
    type Target = InnerDesktopNotificationActor;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DesktopNotificationActor {
    pub fn start<R: Runtime>(
        app: AppHandle<R>,
        daemon_client: Option<Arc<DaemonClient>>,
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

    pub(crate) fn start_with_paths<R: Runtime>(
        app: AppHandle<R>,
        daemon_client: Option<Arc<DaemonClient>>,
        activations: Arc<NotificationActivations>,
        settings_path: Option<PathBuf>,
        diagnostics_path: Option<PathBuf>,
    ) -> Self {
        let registered_client = daemon_client.map(|client| {
            ensure_server_lifecycle_registered();
            Arc::new(client.with_lifecycle::<RegisteredLifecycle>())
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
                kind: AttentionKind::System,
                title,
                body,
                episode_id: None,
                target,
            },
            reply: None,
        });
    }

    pub fn handle_os_click(&self, target: NavigationTarget) {
        let _ = self.tx.send(ActorCmd::HandleOsClick(target));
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
        descriptor: &crate::terminal::paired_daemon::Descriptor,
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
        crate::permissions::current_bundle_identity().0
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

fn monotonic_wall_now_ms(last_now_ms: &mut u64) -> u64 {
    let now = unix_now_ms().max(*last_now_ms);
    *last_now_ms = now;
    now
}

#[allow(clippy::too_many_arguments)]
async fn run_actor_loop<R: Runtime>(
    mut rx: mpsc::UnboundedReceiver<ActorCmd>,
    app: AppHandle<R>,
    daemon_client: Option<Arc<DaemonClient>>,
    activations: Arc<NotificationActivations>,
    audio: Arc<NotificationAudioPlayer>,
    initial_settings: NotificationSettings,
    settings_path: Option<PathBuf>,
    diagnostics_path: Option<PathBuf>,
    bundle_or_aumid: Option<String>,
    app_id: String,
) {
    let mut last_now_ms = unix_now_ms();

    let mut kernel = ferryx_notify::AttentionKernel::new(initial_settings);
    let mut session_meta: HashMap<String, CachedSessionMeta> = HashMap::new();
    let mut paired_owners = PairedOwners::default();
    let (owner_tx, mut owner_rx) = mpsc::unbounded_channel::<PairedAnswer>();
    // Counts banner clicks: one that waited for an owner gives way to a later one.
    let mut last_click = 0_u64;
    let mut active_browser_approvals: HashSet<String> = HashSet::new();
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
                                .map_err(crate::ipc::IpcError::internal)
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

    // Coalescing diagnostics snapshot writer.
    let diag_pending = Arc::new(Mutex::new(None::<NotificationDiagnostics>));
    let diag_notify = Arc::new(Notify::new());
    if let Some(path) = diagnostics_path {
        let pending = Arc::clone(&diag_pending);
        let notify = Arc::clone(&diag_notify);
        let cancel = shutdown.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = notify.notified() => {}
                }
                loop {
                    let next = pending.lock().take();
                    let Some(diag) = next else { break };
                    let p = path.clone();
                    let _ = run_blocking(move || {
                        if let Err(err) = settings_store::save_diagnostics_to_path(&p, &diag) {
                            tracing::debug!(%err, "failed to persist notification diagnostics");
                        }
                        Ok(())
                    })
                    .await;
                    if cancel.is_cancelled() {
                        return;
                    }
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

    // Emit initial snapshot / diagnostics cleanly (without blocking the async Tokio worker).
    let initial_perm_status = run_blocking(|| Ok(query_fresh_permission_status()))
        .await
        .unwrap_or_else(|_| NotificationPermissionStatusFallback::status());
    let mut cached_perm_summary = format_permission_summary(&initial_perm_status);

    let enqueue_diag = |kernel: &ferryx_notify::AttentionKernel,
                        perm_summary: &str,
                        bundle_or_aumid: &Option<String>| {
        let diag = build_diagnostics(kernel, bundle_or_aumid.clone(), perm_summary.to_string());
        *diag_pending.lock() = Some(diag);
        diag_notify.notify_one();
    };
    enqueue_diag(&kernel, &cached_perm_summary, &bundle_or_aumid);

    loop {
        let loop_now = monotonic_wall_now_ms(&mut last_now_ms);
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

        tokio::select! {
            biased;
            Some(answer) = owner_rx.recv() => {
                let t = monotonic_wall_now_ms(&mut last_now_ms);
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
                            navigate_to_target(&app, &paired_owners, target);
                        }
                    }
                }
            }
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                let t = monotonic_wall_now_ms(&mut last_now_ms);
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
                                    .map_err(crate::ipc::IpcError::internal)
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
                        let status = run_blocking(|| Ok(query_fresh_permission_status()))
                            .await
                            .unwrap_or_else(|_| NotificationPermissionStatusFallback::status());
                        cached_perm_summary = format_permission_summary(&status);
                        let diag = build_diagnostics(
                            &kernel,
                            bundle_or_aumid.clone(),
                            cached_perm_summary.clone(),
                        );
                        *diag_pending.lock() = Some(diag.clone());
                        diag_notify.notify_one();
                        let _ = reply.send(diag);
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
                    ActorCmd::HandleOsClick(target) => {
                        last_click += 1;
                        if let Some(key) = attention_key_for_navigation(&target, &kernel) {
                            effects_to_run = kernel.apply(
                                AttentionInput::Action(AttentionAction::Acknowledge { key }),
                                t,
                            );
                        }
                        let unknown = app
                            .try_state::<window_registry::WindowRegistry>()
                            .map(|registry| paired_owners.unknown_panes_for(&target, &registry))
                            .unwrap_or_default();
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
                            None => navigate_to_target(&app, &paired_owners, target),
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
                        let status = run_blocking(|| Ok(query_fresh_permission_status()))
                            .await
                            .unwrap_or_else(|_| NotificationPermissionStatusFallback::status());
                        cached_perm_summary = format_permission_summary(&status);
                        let probe = if !status.supported {
                            NotificationProbeResult {
                                outcome: NotificationProbeOutcome::Unsupported,
                                status,
                                test_submitted: false,
                            }
                        } else if status.is_blocked() {
                            NotificationProbeResult {
                                outcome: NotificationProbeOutcome::BlockedBySystem,
                                status,
                                test_submitted: false,
                            }
                        } else if status.needs_permission_request() {
                            NotificationProbeResult {
                                outcome: NotificationProbeOutcome::PermissionRequired,
                                status,
                                test_submitted: false,
                            }
                        } else if !send_test {
                            NotificationProbeResult {
                                outcome: NotificationProbeOutcome::Ready,
                                status,
                                test_submitted: false,
                            }
                        } else {
                            let probe_id = format!("test-{t}");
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
                            let submit_app_id = app_id.clone();
                            let submit_acts = Arc::clone(&activations);
                            let submitted = run_blocking(move || {
                                submit_os_banner(&content, &submit_app_id, submit_acts)
                                    .map_err(crate::ipc::IpcError::internal)
                            })
                            .await
                            .is_ok();
                            kernel.diagnostics.push_event(DiagnosticEvent {
                                timestamp_ms: t,
                                kind: "probe_delivery".to_string(),
                                key: Some(key),
                                outcome: if submitted {
                                    "submitted".to_string()
                                } else {
                                    "failed".to_string()
                                },
                                detail: None,
                            });
                            NotificationProbeResult {
                                outcome: if submitted {
                                    NotificationProbeOutcome::Submitted
                                } else {
                                    NotificationProbeOutcome::Failed
                                },
                                status,
                                test_submitted: submitted,
                            }
                        };
                        enqueue_diag(&kernel, &cached_perm_summary, &bundle_or_aumid);
                        let _ = reply.send(probe);
                    }
                }
            }
            _ = sleep_fut => {
                next_deadline_ms = None;
                effects_to_run = kernel.apply(
                    AttentionInput::Tick,
                    monotonic_wall_now_ms(&mut last_now_ms),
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
                        if let Some(gw_state) = app
                            .try_state::<Arc<crate::ipc::remote::RemoteGatewayManager>>()
                            .and_then(|mgr| mgr.state().cloned())
                        {
                            tauri::async_runtime::spawn(async move {
                                let _ = gw_state.acknowledge_push(&session_ref).await;
                            });
                        }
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
                        if let Some(gw_state) = app
                            .try_state::<Arc<crate::ipc::remote::RemoteGatewayManager>>()
                            .and_then(|mgr| mgr.state().cloned())
                        {
                            let sr = format!("{host_id}:{backend_session_id}");
                            let gw = Arc::clone(&gw_state);
                            tauri::async_runtime::spawn(async move {
                                let _ = gw.acknowledge_push(&sr).await;
                            });
                        }
                        if let Some(client) = &daemon_client {
                            let client = Arc::clone(client);
                            let local_host =
                                crate::remote::reference_chat::files::reference_host_id();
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
            if let Some((host, sid)) = session_ref.split_once(':') {
                let key = AttentionKey::Session {
                    host_id: host.to_string(),
                    backend_session_id: sid.to_string(),
                };
                if kernel.items.contains_key(&key) {
                    return Some(key);
                }
            }
            None
        }
    }
}

fn convert_prompt_action(action: crate::agent_control::events::PromptAction) -> PromptAction {
    match action {
        crate::agent_control::events::PromptAction::ToolApproval { tool_name, summary } => {
            PromptAction::ToolApproval { tool_name, summary }
        }
        crate::agent_control::events::PromptAction::PermissionOverlay { scope } => {
            PromptAction::PermissionOverlay { scope }
        }
        crate::agent_control::events::PromptAction::AskOverlay { question, options } => {
            PromptAction::AskOverlay { question, options }
        }
        crate::agent_control::events::PromptAction::Questions { count } => {
            PromptAction::Questions { count }
        }
        crate::agent_control::events::PromptAction::PlanReview { plan_title } => {
            PromptAction::PlanReview { plan_title }
        }
    }
}

fn forward_triage_to_daemon(
    daemon_client: Option<&Arc<DaemonClient>>,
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
    let local_host = crate::remote::reference_chat::files::reference_host_id();
    let target_host = (host_id != "local" && host_id != &local_host).then(|| host_id.clone());
    let payload = crate::agent_control::TriagePayload {
        request_id: uuid::Uuid::new_v4().to_string(),
        session_id: backend_session_id.clone(),
        state: if settled {
            crate::agent_control::TriageState::Done
        } else if snooze_until_ms.is_some() {
            crate::agent_control::TriageState::Snoozed
        } else {
            crate::agent_control::TriageState::Open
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
    client: &DaemonClient,
    session_ref: &str,
    episode_id: &str,
    choice: &str,
) {
    let (host_id, session_id) = match session_ref.split_once(':') {
        Some((h, s)) => (h.to_string(), s.to_string()),
        None => ("local".to_string(), session_ref.to_string()),
    };
    let local_host = crate::remote::reference_chat::files::reference_host_id();
    let remote_host = (host_id != "local" && host_id != local_host).then_some(host_id);

    if remote_host.is_none() {
        if let Ok(Some(prompt)) = client.agent_prompt_get(session_id.clone(), None).await {
            let option_key = prompt
                .options
                .iter()
                .find(|opt| opt.label.eq_ignore_ascii_case(choice) || opt.key == choice)
                .map(|opt| opt.key.clone());
            let answer = if let Some(key) = option_key {
                crate::daemon::protocol::AgentPromptAnswerInput {
                    key: Some(key),
                    ..Default::default()
                }
            } else {
                crate::daemon::protocol::AgentPromptAnswerInput {
                    text: Some(choice.to_string()),
                    ..Default::default()
                }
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
async fn look_up_paired_owner(client: &DaemonClient, proxy_id: &str) -> OwnerLookup {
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
    client: Arc<DaemonClient>,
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
    client: Arc<DaemonClient>,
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
    paired_owners: &PairedOwners,
    target: NavigationTarget,
) {
    let registry = app.try_state::<window_registry::WindowRegistry>();
    let pane_session_id = paired_owners.proxy_id_of(&target, |proxy_id| {
        registry
            .as_ref()
            .is_some_and(|registry| registry.owner(proxy_id).is_some())
    });
    window_registry::dispatch_attention_navigation(app, target, pane_session_id);
}

/// Takes in what the daemon said about a proxy id: what was filed under it goes to its owner, then
/// the held events follow. Returns whether the lookup has to be retried.
fn ingest_paired_owner(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<String, CachedSessionMeta>,
    paired_owners: &mut PairedOwners,
    proxy_id: &str,
    lookup: OwnerLookup,
    now_ms: u64,
    effects: &mut Vec<KernelEffect>,
) -> bool {
    let settled = paired_owners.settle(proxy_id, lookup);
    if let Some(owner) = &settled.owner {
        let proxy_meta = session_meta.remove(proxy_id);
        let meta = session_meta.entry(owner.session_id.clone()).or_default();
        meta.host_id.clone_from(&owner.host_id);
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
    session_meta: &mut HashMap<String, CachedSessionMeta>,
    event: DaemonRemoteEvent,
    owner: Option<&PairedOwner>,
    now_ms: u64,
) -> Vec<KernelEffect> {
    match owner {
        Some(owner) => ingest_paired_pane_event(kernel, session_meta, event, owner, now_ms),
        None => ingest_daemon_event(kernel, session_meta, event, now_ms),
    }
}

/// Files an event of a paired pane's proxy under the session its owner runs, so the pane has one
/// item. Agent state the owner reports itself wins over what this daemon reads from the output.
fn ingest_paired_pane_event(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<String, CachedSessionMeta>,
    mut event: DaemonRemoteEvent,
    owner: &PairedOwner,
    now_ms: u64,
) -> Vec<KernelEffect> {
    let meta = session_meta.entry(owner.session_id.clone()).or_default();
    meta.host_id.clone_from(&owner.host_id);
    if meta.reported_by_owner {
        let key = AttentionKey::Session {
            host_id: owner.host_id.clone(),
            backend_session_id: owner.session_id.clone(),
        };
        let from_owner = match event.event.as_str() {
            crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA => true,
            // Closing the pane here does not end the session there.
            crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED => kernel
                .items
                .get(&key)
                .is_none_or(|item| item.kind.is_agent()),
            _ => false,
        };
        if from_owner {
            return Vec::new();
        }
    }
    event.payload["sessionId"] = serde_json::Value::String(owner.session_id.clone());
    ingest_daemon_event(kernel, session_meta, event, now_ms)
}

fn ingest_daemon_event(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<String, CachedSessionMeta>,
    event: DaemonRemoteEvent,
    now_ms: u64,
) -> Vec<KernelEffect> {
    match event.event.as_str() {
        crate::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL => {
            let Some(session_id) = event
                .payload
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return Vec::new();
            };
            let meta = session_meta.get(&session_id);
            let host_id = meta
                .map(|m| m.host_id.as_str())
                .filter(|h| !h.is_empty())
                .unwrap_or("local")
                .to_string();
            let workspace_label = meta.and_then(|m| m.workspace_id.clone());
            let terminal_title = meta.and_then(|m| m.title.clone());
            let body = match (&workspace_label, &terminal_title) {
                (Some(ws), Some(title)) => format!("{ws} · {title}"),
                (Some(ws), None) => ws.clone(),
                (None, Some(title)) => title.clone(),
                (None, None) => "A terminal rang the bell".to_string(),
            };
            let key = AttentionKey::Session {
                host_id: host_id.clone(),
                backend_session_id: session_id.clone(),
            };
            kernel.apply(
                AttentionInput::TerminalBell {
                    key,
                    title: "Terminal needs attention".to_string(),
                    body: truncate_text(&sanitize_text(&body), MAX_BODY_LEN),
                    workspace_label,
                    worktree_label: None,
                    target: Some(NavigationTarget::Session {
                        host_id,
                        backend_session_id: session_id,
                        workspace_hint: meta.and_then(|m| m.workspace_id.clone()),
                    }),
                },
                now_ms,
            )
        }
        crate::daemon::protocol::DAEMON_EVENT_DESKTOP_NOTIFICATION => {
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
            let meta = session_meta.get(&session_id);
            let host_id = meta
                .map(|m| m.host_id.as_str())
                .filter(|h| !h.is_empty())
                .unwrap_or("local")
                .to_string();
            let key = AttentionKey::Session {
                host_id: host_id.clone(),
                backend_session_id: session_id.clone(),
            };
            kernel.apply(
                AttentionInput::OscNotification {
                    key,
                    title: truncate_text(&sanitize_text(title), MAX_TITLE_LEN),
                    body: truncate_text(&sanitize_text(body), MAX_BODY_LEN),
                    target: Some(NavigationTarget::Session {
                        host_id,
                        backend_session_id: session_id,
                        workspace_hint: meta.and_then(|m| m.workspace_id.clone()),
                    }),
                },
                now_ms,
            )
        }
        crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA => {
            let Ok(delta) = serde_json::from_value::<AgentAttentionDeltaPayload>(event.payload)
            else {
                return Vec::new();
            };
            let meta = session_meta
                .entry(delta.session_id.clone())
                .or_insert_with(|| CachedSessionMeta {
                    host_id: "local".to_string(),
                    ..Default::default()
                });
            if delta.agent.is_some() {
                meta.agent = delta.agent.clone();
            }
            let host_id = if meta.host_id.is_empty() {
                "local".to_string()
            } else {
                meta.host_id.clone()
            };
            let workspace_label = meta.workspace_id.clone();

            let kind = if delta.read {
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

            let turn_duration_ms = match (delta.state_since_ms, delta.completed_at_ms) {
                (Some(since), Some(done)) if done >= since => Some((done - since) as u64),
                _ => None,
            };
            let active_snooze = delta.snooze_until_ms.filter(|&u| u > now_ms);
            let key = AttentionKey::Session {
                host_id: host_id.clone(),
                backend_session_id: delta.session_id.clone(),
            };
            if let Some(expected_kind) = kind {
                if let Some(existing) = kernel.items.get(&key) {
                    if existing.kind == expected_kind && existing.episode_id == delta.episode_id {
                        if let Some(until) = active_snooze {
                            if existing.status == (AttentionStatus::Snoozed { until_ms: until }) {
                                return Vec::new();
                            }
                        } else if delta.settled_at_ms.is_some()
                            && existing.status == AttentionStatus::Settled
                        {
                            return Vec::new();
                        }
                    }
                }
            }
            let suppressed = delta.settled_at_ms.is_some() || active_snooze.is_some();
            let mut effects = kernel.apply(
                AttentionInput::SessionState {
                    key: key.clone(),
                    episode_id: delta.episode_id,
                    kind,
                    title: truncate_text(&title, MAX_TITLE_LEN),
                    body: truncate_text(&body, MAX_BODY_LEN),
                    workspace_label: workspace_label.clone(),
                    worktree_label: None,
                    agent_label,
                    target: Some(NavigationTarget::Session {
                        host_id,
                        backend_session_id: delta.session_id,
                        workspace_hint: workspace_label,
                    }),
                    prompt_action: delta.prompt_action.map(convert_prompt_action),
                    turn_duration_ms,
                    suppressed,
                },
                now_ms,
            );
            if kind.is_some() {
                if let Some(until_ms) = active_snooze {
                    effects.extend(kernel.apply(
                        AttentionInput::Action(AttentionAction::Snooze {
                            key: key.clone(),
                            until_ms,
                        }),
                        now_ms,
                    ));
                } else if delta.settled_at_ms.is_some() {
                    effects.extend(kernel.apply(
                        AttentionInput::Action(AttentionAction::Settle { key: key.clone() }),
                        now_ms,
                    ));
                }
            }
            effects
        }
        crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED => {
            let Some(session_id) = event
                .payload
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                return Vec::new();
            };
            let host_id = session_meta
                .remove(&session_id)
                .map(|m| m.host_id)
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| "local".to_string());
            kernel.apply(
                AttentionInput::RemoveItem {
                    key: AttentionKey::Session {
                        host_id,
                        backend_session_id: session_id,
                    },
                },
                now_ms,
            )
        }
        crate::daemon::server::SUPERVISOR_PANEL_EVENT => {
            ingest_supervisor_panel_frame(kernel, session_meta, &event.payload, now_ms)
        }
        _ => Vec::new(),
    }
}

fn ingest_supervisor_panel_frame(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<String, CachedSessionMeta>,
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
            let (host_id, backend_session_id) = match session_ref.split_once(':') {
                Some((h, s)) => (h.to_string(), s.to_string()),
                None => ("local".to_string(), session_ref.to_string()),
            };
            let local_host = crate::remote::reference_chat::files::reference_host_id();
            let normalized_host = if host_id == local_host {
                "local".to_string()
            } else {
                host_id
            };
            session_meta.remove(&backend_session_id);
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
    let (raw_host, backend_session_id) = match session_ref.split_once(':') {
        Some((h, s)) => (h.to_string(), s.to_string()),
        None => ("local".to_string(), session_ref.to_string()),
    };
    let local_host = crate::remote::reference_chat::files::reference_host_id();
    let host_id = if raw_host == local_host {
        "local".to_string()
    } else {
        raw_host
    };
    Some((host_id, backend_session_id))
}

fn ingest_panel_snapshot(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<String, CachedSessionMeta>,
    panel: &serde_json::Value,
    now_ms: u64,
) -> Vec<KernelEffect> {
    let Some(sessions) = panel.get("sessions").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut present_keys = HashSet::new();
    let mut present_sids = HashSet::new();
    let mut effects = Vec::new();
    for session in sessions {
        if let Some((host_id, backend_session_id)) = parse_session_ref_key(session) {
            present_sids.insert(backend_session_id.clone());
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
            ref backend_session_id,
            ..
        } = key
        {
            if !present_sids.contains(backend_session_id) {
                session_meta.remove(backend_session_id);
            }
        }
        effects.extend(kernel.apply(AttentionInput::RemoveItem { key }, now_ms));
    }
    effects
}

fn ingest_fleet_session(
    kernel: &mut ferryx_notify::AttentionKernel,
    session_meta: &mut HashMap<String, CachedSessionMeta>,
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

    session_meta.insert(
        backend_session_id.clone(),
        CachedSessionMeta {
            host_id: host_id.clone(),
            agent: agent.clone(),
            workspace_id: workspace_id.clone(),
            title: title_str.clone(),
            reported_by_owner: host_id != "local",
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
    let ownership = session
        .pointer("/attention/axes/ownership")
        .and_then(|v| v.as_str());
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
            serde_json::from_value::<crate::agent_control::events::PromptAction>(v.clone()).ok()
        })
        .map(convert_prompt_action);
    let turn_duration_ms = session.get("turnDurationMs").and_then(|v| v.as_u64());

    let kind = if read || ownership == Some("supervisor") {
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
    if let Some(expected_kind) = kind {
        if let Some(existing) = kernel.items.get(&key) {
            if existing.kind == expected_kind && existing.episode_id == episode_id {
                if let Some(until) = active_snooze {
                    if existing.status == (AttentionStatus::Snoozed { until_ms: until }) {
                        return Vec::new();
                    }
                } else if settled_at_ms.is_some() && existing.status == AttentionStatus::Settled {
                    return Vec::new();
                }
            }
        }
    }
    let suppressed = settled_at_ms.is_some() || active_snooze.is_some();
    let mut effects = kernel.apply(
        AttentionInput::SessionState {
            key: key.clone(),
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
        },
        now_ms,
    );
    if kind.is_some() {
        if let Some(until_ms) = active_snooze {
            effects.extend(kernel.apply(
                AttentionInput::Action(AttentionAction::Snooze {
                    key: key.clone(),
                    until_ms,
                }),
                now_ms,
            ));
        } else if settled_at_ms.is_some() {
            effects.extend(kernel.apply(
                AttentionInput::Action(AttentionAction::Settle { key: key.clone() }),
                now_ms,
            ));
        }
    }
    effects
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::Listener;

    fn test_actor() -> (
        tauri::App<tauri::test::MockRuntime>,
        DesktopNotificationActor,
        tempfile::TempDir,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let app = tauri::test::mock_builder()
            .manage(crate::window_registry::WindowRegistry::default())
            .manage(crate::window_registry::AttentionNavigationQueue::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let main = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .unwrap();
        let _ = main;
        let activations = Arc::new(NotificationActivations::new());
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            None,
            activations,
            Some(dir.path().join("notification-settings.json")),
            Some(dir.path().join("notification-diagnostics.json")),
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
        assert!(dir.path().join("notification-diagnostics.json").is_file());
    }

    #[tokio::test]
    async fn actor_deduplicates_duplicate_mail_alerts_and_handles_os_click_navigation() {
        let (app, actor, _dir) = test_actor();
        let secondary =
            tauri::WebviewWindowBuilder::new(&app, "ws-2", tauri::WebviewUrl::default())
                .build()
                .unwrap();
        crate::window_registry::record_owner(app.handle(), "bk-42", "ws-2");
        crate::window_registry::mark_window_navigation_ready(app.handle(), "ws-2");

        let (nav_tx, nav_rx) = std::sync::mpsc::channel();
        secondary.listen(
            crate::window_registry::ATTENTION_NAVIGATE_EVENT,
            move |ev| {
                let _ = nav_tx.send(ev.payload().to_string());
            },
        );

        actor.ingest_remote_event(DaemonRemoteEvent {
            event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA.to_string(),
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
            event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA.to_string(),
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
            event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA.to_string(),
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
    fn delta_hook_completion_without_outcome_triggers_completed_attention() {
        let mut kernel = ferryx_notify::AttentionKernel::default();
        let mut session_meta = HashMap::new();

        // Hook completion: state=idle, outcome=None, completedAtMs=Some, episodeId="done:..."
        let effects = ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            DaemonRemoteEvent {
                event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA.to_string(),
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
            DaemonRemoteEvent {
                event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA.to_string(),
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
            DaemonRemoteEvent {
                event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA.to_string(),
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
            DaemonRemoteEvent {
                event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA.to_string(),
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
            DaemonRemoteEvent {
                event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA.to_string(),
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
        ingest_fleet_session(&mut kernel, &mut session_meta, &fleet_session, 2_100);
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
            DaemonRemoteEvent {
                event: crate::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL.to_string(),
                payload: serde_json::json!({ "sessionId": "bk-bell" }),
            },
            1_000,
        );
        ingest_daemon_event(
            &mut kernel,
            &mut session_meta,
            DaemonRemoteEvent {
                event: crate::daemon::protocol::DAEMON_EVENT_DESKTOP_NOTIFICATION.to_string(),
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
            DaemonRemoteEvent {
                event: crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA.to_string(),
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
    fn a_paired_panes_alert_is_filed_under_its_owners_session() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings.osc_notifications = true;
        let owner_key = AttentionKey::Session {
            host_id: "omarchy".into(),
            backend_session_id: "owner-1".into(),
        };
        for event in [
            crate::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL,
            crate::daemon::protocol::DAEMON_EVENT_DESKTOP_NOTIFICATION,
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
                crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA,
                serde_json::json!({
                    "sequence": 1,
                    "state": "working",
                    "stateSource": "provider",
                    "read": false
                }),
            ),
            paired_event(
                crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED,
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
            crate::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL,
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
                crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA,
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
    fn paired_descriptor(proxy_id: &str) -> crate::terminal::paired_daemon::Descriptor {
        let epoch = crate::scoped_contracts::Epoch(1);
        crate::terminal::paired_daemon::Descriptor {
            host_id: "omarchy".into(),
            generation: epoch,
            target: crate::remote::machine_protocol::RemoteTerminalTarget {
                machine_id: "machine-1".into(),
                daemon_epoch: epoch,
                session_id: proxy_id.replace("daemon-session:p", "owner-"),
            },
            after_sequence: None,
        }
    }

    /// A daemon that names the owner of every paired pane. Each lookup is reported with a sender,
    /// and its answer waits until that sender is used or dropped.
    #[cfg(unix)]
    fn paired_daemon(
        socket: &std::path::Path,
    ) -> (
        tokio::task::JoinHandle<()>,
        mpsc::UnboundedReceiver<(String, oneshot::Sender<()>)>,
    ) {
        use crate::daemon::protocol::DaemonResponse;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let (lookup_tx, lookups) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let lookup_tx = lookup_tx.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let response = match serde_json::from_str::<DaemonRequest>(&line) {
                            Ok(DaemonRequest::Handshake { .. }) => serde_json::json!({
                                "type": "handshakeOk",
                                "version": crate::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                                "pid": 1,
                                "epoch": 1,
                                "capabilities": [
                                    crate::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1,
                                    "pairedHostInventoryV1"
                                ]
                            }),
                            Ok(DaemonRequest::PairedTerminalDescriptor { session_id }) => {
                                let descriptor = Some(paired_descriptor(&session_id));
                                let (answer, answered) = oneshot::channel();
                                let _ = lookup_tx.send((session_id, answer));
                                let _ = answered.await;
                                serde_json::to_value(DaemonResponse::PairedTerminalDescriptorOk {
                                    descriptor,
                                })
                                .unwrap()
                            }
                            _ => break,
                        };
                        let line = format!("{response}\n");
                        if writer.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (server, lookups)
    }

    /// An app with the windows "main", focused last, and "ws-test", and the windows clicks open.
    #[cfg(unix)]
    fn two_windows() -> (
        tauri::App<tauri::test::MockRuntime>,
        mpsc::UnboundedReceiver<&'static str>,
    ) {
        let registry = crate::window_registry::WindowRegistry::default();
        registry.note_focused("main");
        let queue = crate::window_registry::AttentionNavigationQueue::default();
        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (navigated_tx, navigated) = mpsc::unbounded_channel();
        for label in ["main", "ws-test"] {
            queue.mark_ready(label);
            let window =
                tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::default())
                    .build()
                    .unwrap();
            let navigated_tx = navigated_tx.clone();
            window.listen(
                crate::window_registry::ATTENTION_NAVIGATE_EVENT,
                move |_| {
                    let _ = navigated_tx.send(label);
                },
            );
        }
        app.manage(queue);
        (app, navigated)
    }

    #[cfg(unix)]
    async fn next<T>(events: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("an event arrives")
            .expect("the channel is open")
    }

    #[cfg(unix)]
    fn session_click(host_id: &str, session_id: &str) -> NavigationTarget {
        NavigationTarget::Session {
            host_id: host_id.into(),
            backend_session_id: session_id.into(),
            workspace_hint: None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_click_finds_the_window_of_a_pane_that_raised_no_alert_yet() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (server, lookups) = paired_daemon(&socket);
        drop(lookups);
        let (app, mut navigated) = two_windows();
        crate::window_registry::record_owner(app.handle(), "daemon-session:p1", "ws-test");
        crate::window_registry::record_owner(app.handle(), "daemon-session:p2", "main");
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            None,
            None,
        );

        actor.handle_os_click(session_click("omarchy", "owner-1"));
        assert_eq!(next(&mut navigated).await, "ws-test");
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_pane_is_looked_up_when_a_window_shows_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (server, mut lookups) = paired_daemon(&socket);
        let (app, _navigated) = two_windows();
        app.manage(DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            None,
            None,
        ));

        crate::window_registry::record_viewer(app.handle(), "daemon-session:p1", "ws-test");
        assert_eq!(next(&mut lookups).await.0, "daemon-session:p1");
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_click_on_an_attached_pane_needs_no_answer_from_the_daemon() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        // Connections are queued by the listener and never answered.
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (app, mut navigated) = two_windows();
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            None,
            None,
        );
        app.manage(actor.clone());

        actor.learn_paired_owner("daemon-session:p1", &paired_descriptor("daemon-session:p1"));
        crate::window_registry::record_viewer(app.handle(), "daemon-session:p1", "ws-test");
        actor.handle_os_click(session_click("omarchy", "owner-1"));
        assert_eq!(next(&mut navigated).await, "ws-test");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_click_that_waited_for_an_owner_does_not_undo_a_later_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (server, mut lookups) = paired_daemon(&socket);
        let settings_path = dir.path().join("notification-settings.json");
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings_store::save_settings_to_path(&settings_path, &settings).unwrap();
        let (app, mut navigated) = two_windows();
        crate::window_registry::record_owner(app.handle(), "daemon-session:p1", "ws-test");
        crate::window_registry::record_owner(app.handle(), "local-1", "main");
        let (filed_tx, mut filed) = mpsc::unbounded_channel();
        app.listen(ATTENTION_SNAPSHOT_UPDATED_EVENT, move |event| {
            let snapshot: AttentionSnapshot = serde_json::from_str(event.payload()).unwrap();
            if !snapshot.items.is_empty() {
                let _ = filed_tx.send(());
            }
        });
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            Some(settings_path),
            None,
        );

        actor.ingest_remote_event(numbered_bell(1));
        let _bell_lookup = next(&mut lookups).await;
        actor.handle_os_click(session_click("omarchy", "owner-1"));
        let (_, answer_click) = next(&mut lookups).await;
        actor.handle_os_click(session_click("local", "local-1"));
        assert_eq!(next(&mut navigated).await, "main");

        // The first click's lookup also files the held bell, which tells that it was answered.
        let _ = answer_click.send(());
        next(&mut filed).await;
        actor.handle_os_click(session_click("local", "local-1"));
        assert_eq!(next(&mut navigated).await, "main");
        server.abort();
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
            .manage(crate::window_registry::WindowRegistry::default())
            .manage(crate::window_registry::AttentionNavigationQueue::default())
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

    #[tokio::test]
    async fn monotonic_wall_clock_and_observe_future_timestamp_clamped() {
        let mut last = unix_now_ms().saturating_add(60_000);
        let first = monotonic_wall_now_ms(&mut last);
        assert!(first >= last);
        let second = monotonic_wall_now_ms(&mut last);
        assert!(second >= first);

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
                                        "version": crate::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                                        "pid": 1,
                                        "epoch": 1,
                                        "capabilities": [
                                            crate::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1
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
                                            &crate::daemon::protocol::DaemonResponse::UpdateDesktopPresenceOk,
                                        )
                                        .unwrap()
                                    }
                                }
                                DaemonRequest::RemoteSetWindowFocused { .. } => {
                                    serde_json::to_string(
                                        &crate::daemon::protocol::DaemonResponse::RemoteSetWindowFocusedOk,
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
                .manage(crate::window_registry::WindowRegistry::default())
                .manage(crate::window_registry::AttentionNavigationQueue::default())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let activations = Arc::new(NotificationActivations::new());
            let client = Arc::new(DaemonClient::new_with_socket(socket));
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
}

/// Clicks on a paired pane's banner, against the app's real windows.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon::protocol::{
        DaemonRemoteEvent, DaemonRequest, DaemonResponse, DAEMON_EVENT_TERMINAL_BELL,
        DAEMON_PROTOCOL_VERSION, HANDSHAKE_FULL_CAPABILITIES_V1,
    };
    use ferryx_notify::{AttentionSnapshot, NotificationSettings};
    use std::time::Duration;
    use tauri::Listener;
    use tokio::sync::{mpsc, oneshot};

    fn paired_descriptor(proxy_id: &str) -> crate::terminal::paired_daemon::Descriptor {
        let epoch = crate::scoped_contracts::Epoch(1);
        crate::terminal::paired_daemon::Descriptor {
            host_id: "omarchy".into(),
            generation: epoch,
            target: crate::remote::machine_protocol::RemoteTerminalTarget {
                machine_id: "machine-1".into(),
                daemon_epoch: epoch,
                session_id: proxy_id.replace("daemon-session:p", "owner-"),
            },
            after_sequence: None,
        }
    }

    /// A daemon that names the owner of every paired pane. Each lookup is reported with a sender,
    /// and its answer waits until that sender is used or dropped.
    fn paired_daemon(
        socket: &std::path::Path,
    ) -> (
        tokio::task::JoinHandle<()>,
        mpsc::UnboundedReceiver<(String, oneshot::Sender<()>)>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let (lookup_tx, lookups) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let lookup_tx = lookup_tx.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let response = match serde_json::from_str::<DaemonRequest>(&line) {
                            Ok(DaemonRequest::Handshake { .. }) => serde_json::json!({
                                "type": "handshakeOk",
                                "version": DAEMON_PROTOCOL_VERSION,
                                "pid": 1,
                                "epoch": 1,
                                "capabilities": [
                                    HANDSHAKE_FULL_CAPABILITIES_V1,
                                    "pairedHostInventoryV1"
                                ]
                            }),
                            Ok(DaemonRequest::PairedTerminalDescriptor { session_id }) => {
                                let descriptor = Some(paired_descriptor(&session_id));
                                let (answer, answered) = oneshot::channel();
                                let _ = lookup_tx.send((session_id, answer));
                                let _ = answered.await;
                                serde_json::to_value(DaemonResponse::PairedTerminalDescriptorOk {
                                    descriptor,
                                })
                                .unwrap()
                            }
                            _ => break,
                        };
                        let line = format!("{response}\n");
                        if writer.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (server, lookups)
    }

    /// An app with the windows "main", focused last, and "ws-test", and the windows clicks open.
    fn two_windows() -> (
        tauri::App<tauri::test::MockRuntime>,
        mpsc::UnboundedReceiver<&'static str>,
    ) {
        let registry = window_registry::WindowRegistry::default();
        registry.note_focused("main");
        let queue = window_registry::AttentionNavigationQueue::default();
        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (navigated_tx, navigated) = mpsc::unbounded_channel();
        for label in ["main", "ws-test"] {
            queue.mark_ready(label);
            let window =
                tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::default())
                    .build()
                    .unwrap();
            let navigated_tx = navigated_tx.clone();
            window.listen(window_registry::ATTENTION_NAVIGATE_EVENT, move |_| {
                let _ = navigated_tx.send(label);
            });
        }
        app.manage(queue);
        (app, navigated)
    }

    async fn next<T>(events: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("an event arrives")
            .expect("the channel is open")
    }

    fn session_click(host_id: &str, session_id: &str) -> NavigationTarget {
        NavigationTarget::Session {
            host_id: host_id.into(),
            backend_session_id: session_id.into(),
            workspace_hint: None,
        }
    }

    #[tokio::test]
    async fn a_click_finds_the_window_of_a_pane_that_raised_no_alert_yet() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (server, lookups) = paired_daemon(&socket);
        drop(lookups);
        let (app, mut navigated) = two_windows();
        window_registry::record_owner(app.handle(), "daemon-session:p1", "ws-test");
        window_registry::record_owner(app.handle(), "daemon-session:p2", "main");
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            None,
            None,
        );

        actor.handle_os_click(session_click("omarchy", "owner-1"));
        assert_eq!(next(&mut navigated).await, "ws-test");
        server.abort();
    }

    #[tokio::test]
    async fn a_pane_is_looked_up_when_a_window_shows_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (server, mut lookups) = paired_daemon(&socket);
        let (app, _navigated) = two_windows();
        app.manage(DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            None,
            None,
        ));

        window_registry::record_viewer(app.handle(), "daemon-session:p1", "ws-test");
        assert_eq!(next(&mut lookups).await.0, "daemon-session:p1");
        server.abort();
    }

    #[tokio::test]
    async fn a_click_on_an_attached_pane_needs_no_answer_from_the_daemon() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        // Connections are queued by the listener and never answered.
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (app, mut navigated) = two_windows();
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            None,
            None,
        );
        app.manage(actor.clone());

        actor.learn_paired_owner("daemon-session:p1", &paired_descriptor("daemon-session:p1"));
        window_registry::record_viewer(app.handle(), "daemon-session:p1", "ws-test");
        actor.handle_os_click(session_click("omarchy", "owner-1"));
        assert_eq!(next(&mut navigated).await, "ws-test");
    }

    #[tokio::test]
    async fn a_click_that_waited_for_an_owner_does_not_undo_a_later_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (server, mut lookups) = paired_daemon(&socket);
        let settings_path = dir.path().join("notification-settings.json");
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings_store::save_settings_to_path(&settings_path, &settings).unwrap();
        let (app, mut navigated) = two_windows();
        window_registry::record_owner(app.handle(), "daemon-session:p1", "ws-test");
        window_registry::record_owner(app.handle(), "local-1", "main");
        let (filed_tx, mut filed) = mpsc::unbounded_channel();
        app.listen(ATTENTION_SNAPSHOT_UPDATED_EVENT, move |event| {
            let snapshot: AttentionSnapshot = serde_json::from_str(event.payload()).unwrap();
            if !snapshot.items.is_empty() {
                let _ = filed_tx.send(());
            }
        });
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            Some(settings_path),
            None,
        );

        actor.ingest_remote_event(DaemonRemoteEvent {
            event: DAEMON_EVENT_TERMINAL_BELL.into(),
            payload: serde_json::json!({ "sessionId": "daemon-session:p1" }),
        });
        let _bell_lookup = next(&mut lookups).await;
        actor.handle_os_click(session_click("omarchy", "owner-1"));
        let (_, answer_click) = next(&mut lookups).await;
        actor.handle_os_click(session_click("local", "local-1"));
        assert_eq!(next(&mut navigated).await, "main");

        // The first click's lookup also files the held bell, which tells that it was answered.
        let _ = answer_click.send(());
        next(&mut filed).await;
        actor.handle_os_click(session_click("local", "local-1"));
        assert_eq!(next(&mut navigated).await, "main");
        server.abort();
    }
}
