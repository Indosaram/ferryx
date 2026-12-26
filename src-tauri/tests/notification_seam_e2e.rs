#![cfg(feature = "desktop")]
//! Full-stack Notification & Attention Seam E2E Regression Suite (WP-11).
//!
//! Covers all 10 mandatory regression scenarios wiring `ferryx_notify`
//! (`AttentionKernel`, `arbitrate_mobile_delivery`), `DesktopNotificationActor`,
//! `ScreenMirror`, `NativeTerminalSurfaceHostState`, `WindowRegistry`,
//! `AttentionNavigationQueue`, `RemoteGatewayState`, `PushActor`, and `push_seal`.

use axum::{extract::State as AxState, http::StatusCode, routing::post, Router};
use bytes::Bytes;
use ferryx_hub::supervisor::goal_report::ReportNotice;
use ferryx_hub::supervisor::push_policy::{AlertKind, AttentionEdge, ChatReplyPush, ReportPush};
use ferryx_lib::daemon::protocol::{
    DaemonRemoteEvent, DaemonStreamMessage, VtQueryOwnership, DAEMON_EVENT_AGENT_ATTENTION_DELTA,
    DAEMON_EVENT_TERMINAL_BELL,
};
use ferryx_lib::daemon::DaemonAttachment;
use ferryx_lib::ipc::remote::RemoteGatewayManager;
use ferryx_lib::native_terminal::surface_host::{
    NativeTerminalEvent, NativeTerminalSurfaceHostState,
};
use ferryx_lib::notification::activation::NotificationActivation;
use ferryx_lib::notification::actor::BrowserApprovalAlert;
use ferryx_lib::notification::capture_guard::CaptureGuard as GatewayCaptureGuard;
use ferryx_lib::notification::{
    format_notification, query_fresh_permission_status, DesktopNotificationActor,
    DispatchNotificationRequest, NotificationActivations, NotificationContent,
    NotificationProbeOutcome, NotificationSound, NotificationSource, PlaySoundReason,
    ATTENTION_SNAPSHOT_UPDATED_EVENT,
};
use ferryx_lib::remote::apns::{ApnsCredentials, ApnsEnvironment, ApnsSender};
use ferryx_lib::remote::auth::{DeviceAccessScope, DevicePermission};
use ferryx_lib::remote::push::{FinishedMode as RemoteFinishedMode, PushPreferences};
use ferryx_lib::remote::push_seal::{
    decode_key_b64, opaque_structural_key, structural_key, unseal_with_ledger, SealedEnvelope,
    SeqLedger,
};
use ferryx_lib::remote::state::RemoteGatewayState;
use ferryx_lib::terminal::screen_mirror::{ScreenMirror, ScreenSeed};
use ferryx_lib::terminal::{PtyManager, TerminalOutputHub, TerminalService};
use ferryx_lib::window_registry::{
    mark_window_navigation_ready, record_owner, AttentionNavigationQueue, WindowRegistry,
    ATTENTION_NAVIGATE_EVENT,
};
use ferryx_lib::worktree::WorkspaceRegistry;
use ferryx_notify::{
    arbitrate_mobile_delivery, AttentionAction, AttentionInput, AttentionKernel, AttentionKey,
    AttentionKind, AttentionSnapshot, AttentionStatus, BannerContent, CaptureGuard,
    DesktopPresenceSummary, FinishedMode, KernelEffect, MobileDeliveryDecision,
    MobileDevicePresence, MobilePushPrefs, NavigationTarget, NotificationSettings, PushKind,
    SuppressReason, SystemNoticeKind, DONE_SETTLE_MS,
};
use jwt_simple::algorithms::ES256KeyPair;
use parking_lot::Mutex;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{Listener, Manager};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn start_isolated_actor(
    windows: &[&str],
) -> (
    tauri::App<tauri::test::MockRuntime>,
    DesktopNotificationActor,
    tempfile::TempDir,
) {
    start_isolated_actor_with_gateway(windows, None)
}

fn start_isolated_actor_with_gateway(
    windows: &[&str],
    gateway: Option<Arc<RemoteGatewayState>>,
) -> (
    tauri::App<tauri::test::MockRuntime>,
    DesktopNotificationActor,
    tempfile::TempDir,
) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let mut builder = tauri::test::mock_builder()
        .manage(WindowRegistry::default())
        .manage(AttentionNavigationQueue::default());
    if let Some(gw) = gateway {
        builder = builder.manage(Arc::new(RemoteGatewayManager::new(gw)));
    }
    let app = builder
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("mock tauri app");
    for label in windows {
        tauri::WebviewWindowBuilder::new(&app, *label, tauri::WebviewUrl::default())
            .build()
            .expect("build mock window");
    }
    let activations = Arc::new(NotificationActivations::new());
    let actor = {
        let _guard = ENV_LOCK.lock();
        let prev = std::env::var_os("FERRYX_DATA_DIR");
        std::env::set_var("FERRYX_DATA_DIR", dir.path());
        let actor = DesktopNotificationActor::start(app.handle().clone(), None, activations);
        match prev {
            Some(v) => std::env::set_var("FERRYX_DATA_DIR", v),
            None => std::env::remove_var("FERRYX_DATA_DIR"),
        }
        actor
    };
    (app, actor, dir)
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct CapturedApnsSend {
    token: String,
    push_type: Option<String>,
    payload: serde_json::Value,
}

struct MockApnsServer {
    base_url: String,
    sends: tokio::sync::mpsc::UnboundedReceiver<CapturedApnsSend>,
    tasks: tokio::task::JoinSet<()>,
}

impl MockApnsServer {
    async fn start() -> Self {
        let (tx, sends) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/3/device/{token}",
                post(
                    |AxState(tx): AxState<tokio::sync::mpsc::UnboundedSender<CapturedApnsSend>>,
                     axum::extract::Path(token): axum::extract::Path<String>,
                     headers: axum::http::HeaderMap,
                     axum::Json(payload): axum::Json<serde_json::Value>| async move {
                        let push_type = headers
                            .get("apns-push-type")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let _ = tx.send(CapturedApnsSend {
                            token,
                            push_type,
                            payload,
                        });
                        StatusCode::OK
                    },
                ),
            )
            .with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind MockApns loopback listener");
        let addr = listener.local_addr().unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base_url: format!("http://{addr}"),
            sends,
            tasks,
        }
    }

    fn install(&self, state: &Arc<RemoteGatewayState>) {
        let key_pem = ES256KeyPair::generate().to_pem().unwrap();
        let credentials = ApnsCredentials::for_test(key_pem, "HLC2K69Y8G", "5DUM8WPB4C");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let sender = ApnsSender::for_test(
            credentials,
            "com.ferryx.mobile".to_string(),
            client,
            self.base_url.clone(),
        );
        state.push.install_apns_for_test(Arc::new(sender));
    }

    async fn recv_timeout(&mut self, timeout: Duration) -> Option<CapturedApnsSend> {
        tokio::time::timeout(timeout, self.sends.recv())
            .await
            .ok()
            .flatten()
    }

    fn drain(&mut self) -> Vec<CapturedApnsSend> {
        let mut out = Vec::new();
        while let Ok(item) = self.sends.try_recv() {
            out.push(item);
        }
        out
    }
}

impl Drop for MockApnsServer {
    fn drop(&mut self) {
        self.tasks.abort_all();
    }
}

const TEST_SEAL_KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

fn register_sealed_apns_device_with_scope(
    state: &RemoteGatewayState,
    name: &str,
    token: &str,
    scope: DeviceAccessScope,
) -> String {
    let dev_id = pair_device_with_scope(state, name, scope);
    state
        .push
        .store
        .subscribe_apns(&dev_id, token, ApnsEnvironment::Sandbox, true)
        .expect("subscribe apns");
    state
        .push
        .store
        .set_preferences(
            &dev_id,
            &PushPreferences {
                phone_needs_input: Some(true),
                phone_finished_mode: Some(RemoteFinishedMode::EveryTurn),
                phone_error_enabled: Some(true),
                phone_loudness: None,
            },
        )
        .expect("set push prefs");
    state
        .push
        .store
        .set_device_seal_key(&dev_id, Some(TEST_SEAL_KEY_B64.to_string()))
        .expect("register push seal key");
    dev_id
}

fn register_sealed_apns_device(state: &RemoteGatewayState, name: &str, token: &str) -> String {
    register_sealed_apns_device_with_scope(state, name, token, DeviceAccessScope::Mirror)
}

fn new_gateway(dir: &std::path::Path) -> Arc<RemoteGatewayState> {
    let terminal = Arc::new(TerminalService::new(
        Arc::new(PtyManager::new()),
        Arc::new(TerminalOutputHub::default()),
    ));
    Arc::new(RemoteGatewayState::new_with_paths(
        terminal,
        WorkspaceRegistry::new(),
        Some(dir.join("remote-config.json")),
        Some(dir.join("remote-auth.json")),
    ))
}

fn pair_device_with_scope(
    state: &RemoteGatewayState,
    name: &str,
    scope: DeviceAccessScope,
) -> String {
    let code = format!("pair-code-{}", uuid::Uuid::new_v4());
    state
        .auth_manager
        .register_account_machine_capability(&code, DevicePermission::Control, scope, None, None)
        .expect("register device capability");
    let (_, device) = state
        .auth_manager
        .exchange_pairing_code(&code, name)
        .expect("exchange pairing code");
    device.id
}

fn tiny_wav_bytes() -> Vec<u8> {
    let sample_rate: u32 = 44_100;
    let data: [u8; 2] = [0, 0];
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
    wav.extend_from_slice(&data);
    wav
}

// ---------------------------------------------------------------------------
// Scenario 1: Unfocused active pane completes -> desktop banner + sound + badge 1,
// never auto-acked even if Observe arrives while unfocused.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_01_unfocused_active_pane_completes_banner_sound_badge_never_auto_acked() {
    let mut kernel = AttentionKernel::default();
    let key = AttentionKey::Session {
        host_id: "local".into(),
        backend_session_id: "bk-unfocused".into(),
    };

    // Pane is active inside main window, but main window is unfocused.
    kernel.apply(
        AttentionInput::WindowFocus {
            window_label: "main".into(),
            focused: false,
        },
        1_000,
    );
    kernel.apply(
        AttentionInput::Observe {
            window_label: "main".into(),
            activity_mode: "worktrees".into(),
            active_session_ref: Some("local:bk-unfocused".into()),
            interacted_at_ms: Some(1_100),
        },
        1_100,
    );

    let pending = kernel.apply(
        AttentionInput::SessionState {
            key: key.clone(),
            episode_id: Some("ep-1".into()),
            kind: Some(AttentionKind::Completed),
            title: "Claude finished".into(),
            body: "ferryx / feat".into(),
            workspace_label: Some("ferryx".into()),
            worktree_label: Some("feat".into()),
            agent_label: Some("Claude".into()),
            target: Some(NavigationTarget::Session {
                host_id: "local".into(),
                backend_session_id: "bk-unfocused".into(),
                workspace_hint: Some("ws-1".into()),
            }),
            prompt_action: None,
            turn_duration_ms: Some(12_000),
            suppressed: false,
            initial_triage: None,
        },
        1_200,
    );
    assert!(pending.iter().any(|e| matches!(
        e,
        KernelEffect::ScheduleTimer { wake_at_ms } if *wake_at_ms == 1_200 + DONE_SETTLE_MS
    )));

    // Even if Observe fires again while unfocused during settle window, it NEVER auto-acks.
    kernel.apply(
        AttentionInput::Observe {
            window_label: "main".into(),
            activity_mode: "worktrees".into(),
            active_session_ref: Some("local:bk-unfocused".into()),
            interacted_at_ms: Some(2_000),
        },
        2_000,
    );
    assert_ne!(
        kernel.items.get(&key).unwrap().status,
        AttentionStatus::Acknowledged
    );

    // Virtual clock reaches settle deadline -> banner + sound + badge 1.
    let fired = kernel.apply(AttentionInput::Tick, 1_200 + DONE_SETTLE_MS);
    assert!(fired.iter().any(|e| matches!(
        e,
        KernelEffect::ShowDesktopBanner { key: k, sound: true, .. } if k == &key
    )));
    assert!(fired
        .iter()
        .any(|e| matches!(e, KernelEffect::SetBadgeAndTray { count: 1 })));
    assert_eq!(kernel.compute_counts().dock_badge, 1);
    assert_eq!(
        kernel.items.get(&key).unwrap().status,
        AttentionStatus::Active
    );

    // Also verify end-to-end through DesktopNotificationActor (NeedsYou immediate + unfocused).
    let (app, actor, _dir) = start_isolated_actor(&["main"]);
    actor.observe_window_focus("main", false);
    actor
        .observe(
            "main".into(),
            "worktrees".into(),
            Some("local:bk-unfocused".into()),
            Some(1_000),
        )
        .await;
    let (snap_tx, snap_rx) = std::sync::mpsc::channel();
    app.listen(ATTENTION_SNAPSHOT_UPDATED_EVENT, move |ev| {
        let _ = snap_tx.send(ev.payload().to_string());
    });
    actor.ingest_remote_event(DaemonRemoteEvent {
        event: DAEMON_EVENT_AGENT_ATTENTION_DELTA.into(),
        payload: serde_json::json!({
            "sequence": 1,
            "sessionId": "bk-unfocused",
            "state": "blocked",
            "stateSource": "provider",
            "agent": "Claude",
            "episodeId": "ep-1",
            "kind": "approval",
            "read": false
        }),
    });
    let raw = snap_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("snapshot emitted");
    let snap: AttentionSnapshot = serde_json::from_str(&raw).unwrap();
    assert_eq!(snap.counts.dock_badge, 1);
    assert_eq!(snap.items[0].status, AttentionStatus::Active);
    assert!(snap.items[0].banner_shown);
}

// ---------------------------------------------------------------------------
// Scenario 2: terminal_bell: false + \x07 + 150ms later agent finishes ->
// agent banner + sound fires cleanly.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_02_disabled_bell_then_150ms_agent_finish_fires_banner_and_sound() {
    let mut settings = NotificationSettings::default();
    settings.terminal_bell = false;
    let mut kernel = AttentionKernel::new(settings.clone());
    let key = AttentionKey::Session {
        host_id: "local".into(),
        backend_session_id: "bk-bell-off".into(),
    };

    // \x07 arrives with terminal_bell == false -> strict no-op.
    let bell_effects = kernel.apply(
        AttentionInput::TerminalBell {
            key: key.clone(),
            title: "Bell".into(),
            body: "Ring".into(),
            workspace_label: None,
            worktree_label: None,
            target: None,
        },
        1_000,
    );
    assert!(bell_effects.is_empty());
    assert!(!kernel.items.contains_key(&key));

    // 150ms later agent finishes -> schedules settle -> fires banner + sound cleanly.
    kernel.apply(
        AttentionInput::SessionState {
            key: key.clone(),
            episode_id: Some("ep-agent".into()),
            kind: Some(AttentionKind::Completed),
            title: "Codex finished".into(),
            body: "Task complete".into(),
            workspace_label: None,
            worktree_label: None,
            agent_label: Some("Codex".into()),
            target: None,
            prompt_action: None,
            turn_duration_ms: Some(15_000),
            suppressed: false,
            initial_triage: None,
        },
        1_150,
    );
    let settled = kernel.apply(AttentionInput::Tick, 1_150 + DONE_SETTLE_MS);
    assert!(settled.iter().any(|e| matches!(
        e,
        KernelEffect::ShowDesktopBanner { key: k, sound: true, .. } if k == &key
    )));
    assert_eq!(kernel.compute_counts().dock_badge, 1);

    // Also verify via DesktopNotificationActor.
    let (_app, actor, _dir) = start_isolated_actor(&["main"]);
    let mut actor_settings = actor.get_settings().await;
    actor_settings.terminal_bell = false;
    actor.set_settings(actor_settings).await.unwrap();
    actor.observe_window_focus("main", false);

    actor.ingest_remote_event(DaemonRemoteEvent {
        event: DAEMON_EVENT_TERMINAL_BELL.into(),
        payload: serde_json::json!({ "sessionId": "bk-bell-off" }),
    });
    assert_eq!(actor.get_snapshot().await.counts.dock_badge, 0);

    actor.ingest_remote_event(DaemonRemoteEvent {
        event: DAEMON_EVENT_AGENT_ATTENTION_DELTA.into(),
        payload: serde_json::json!({
            "sequence": 2,
            "sessionId": "bk-bell-off",
            "state": "blocked",
            "stateSource": "provider",
            "agent": "Codex",
            "episodeId": "ep-agent-live",
            "kind": "approval",
            "read": false
        }),
    });
    let snap = actor.get_snapshot().await;
    assert_eq!(snap.counts.dock_badge, 1);
    assert!(snap.items[0].banner_shown);
}

// ---------------------------------------------------------------------------
// Scenario 3: PTY attach history / Snapshot / Gap replay containing \x07 and
// OSC 9/777 -> 0 alerts emitted.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_03_pty_history_snapshot_and_gap_replay_emit_zero_alerts() {
    // 3a. Daemon ScreenMirror replay (`from_seed`, `feed_replay`) emits 0 BEL & 0 OSC 9/777.
    let replay_bytes = b"\x07\x1b]9;history-osc9\x07\x1b]777;notify;OldTitle;OldBody\x07prompt> ";
    let mut mirror = ScreenMirror::new(80, 24).expect("screen mirror");
    mirror.feed_replay(replay_bytes);
    let after_replay = mirror.take_terminal_alerts();
    assert!(
        after_replay.is_empty(),
        "feed_replay must emit 0 alerts, got {after_replay:?}"
    );

    let mut seeded = ScreenMirror::from_seed(&ScreenSeed {
        cols: 80,
        rows: 24,
        bytes: replay_bytes.to_vec(),
    })
    .expect("seeded screen mirror");
    let after_seed = seeded.take_terminal_alerts();
    assert!(
        after_seed.is_empty(),
        "from_seed must emit 0 alerts, got {after_seed:?}"
    );

    // Live output after replay DOES emit BEL and OSC 9/777.
    mirror.feed(b"\x07\x1b]777;notify;LiveTitle;LiveBody\x07");
    let live_alerts = mirror.take_terminal_alerts();
    assert_eq!(live_alerts.bell_count, 1);
    assert_eq!(live_alerts.notifications.len(), 1);
    assert_eq!(live_alerts.notifications[0].title, "LiveTitle");

    // 3b. NativeTerminalSurfaceHostState attach history + Lagged replay emits 0 Bell events.
    let host_state = NativeTerminalSurfaceHostState::default();
    let bell_events = Arc::new(Mutex::new(Vec::new()));
    let bell_sink = Arc::clone(&bell_events);
    host_state.set_event_sink(Arc::new(move |ev| {
        if let NativeTerminalEvent::Bell(payload) = ev {
            bell_sink.lock().push(payload);
        }
    }));

    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let session_id = "term-replay-mute";
    host_state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(
            session_id,
            DaemonAttachment {
                session_id: session_id.into(),
                epoch: 1,
                start_sequence: Some(1),
                end_sequence: Some(1),
                gap: None,
                history: Bytes::from_static(replay_bytes),
                history_segments: Vec::new(),
                pty_cols: None,
                pty_rows: None,
                remote_generation: None,
                vt_query_ownership: VtQueryOwnership::Client,
                messages: rx,
                stream_task: tokio::spawn(std::future::pending()),
            },
            None,
        )
        .expect("attach history");

    let mut updates = host_state.subscribe_session_update(session_id).unwrap();
    tx.send(DaemonStreamMessage::Lagged {
        session_id: Cow::Borrowed(session_id),
        requested_after_sequence: 1,
        available_from_sequence: 5,
        start_sequence: Some(5),
        end_sequence: Some(5),
        history: Bytes::from_static(replay_bytes),
        segments: Vec::new(),
        replay_is_delta: None,
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), updates.changed())
        .await
        .expect("lagged replay processed")
        .unwrap();
    assert!(
        bell_events.lock().is_empty(),
        "attach history and Lagged replay must emit 0 Bell events"
    );

    // Live output on the same attached session DOES emit Bell.
    tx.send(DaemonStreamMessage::Output {
        session_id: Cow::Borrowed(session_id),
        sequence: 6,
        data: Bytes::from_static(b"\x07"),
        metrics_read_unix_micros: None,
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), updates.changed())
        .await
        .expect("live bell processed")
        .unwrap();
    assert_eq!(bell_events.lock().len(), 1);
    host_state.close_session(session_id);
}

// ---------------------------------------------------------------------------
// Scenario 4: Multi-window (main + ws-2): close main, click OS notification
// for ws-2 while ws-2 is in Mail mode -> ws-2 receives attention_navigate,
// switches to worktrees/pane, withdraws banner, badge drops to 0.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_04_multi_window_close_main_os_click_routes_to_ws2_and_clears_badge() {
    let (app, actor, _dir) = start_isolated_actor(&["main", "ws-2"]);
    let handle = app.handle();
    record_owner(handle, "bk-ws2", "ws-2");
    mark_window_navigation_ready(handle, "ws-2");

    // ws-2 is focused in Mail mode (NOT observing terminal session bk-ws2).
    actor.observe_window_focus("ws-2", true);
    actor
        .observe("ws-2".into(), "mail".into(), None, Some(1_000))
        .await;

    // Close main window.
    if let Some(main_win) = app.get_webview_window("main") {
        let _ = main_win.close();
    }
    actor.observe_window_closed("main");

    let secondary = app.get_webview_window("ws-2").expect("ws-2 alive");
    let (nav_tx, nav_rx) = std::sync::mpsc::channel();
    secondary.listen(ATTENTION_NAVIGATE_EVENT, move |ev| {
        let _ = nav_tx.send(ev.payload().to_string());
    });

    // Agent in bk-ws2 needs attention -> alert is NOT suppressed because ws-2 is in Mail mode.
    actor.ingest_remote_event(DaemonRemoteEvent {
        event: DAEMON_EVENT_AGENT_ATTENTION_DELTA.into(),
        payload: serde_json::json!({
            "sequence": 1,
            "sessionId": "bk-ws2",
            "state": "blocked",
            "stateSource": "provider",
            "agent": "Claude",
            "episodeId": "ep-ws2",
            "kind": "approval",
            "read": false
        }),
    });
    let snap_before = actor.get_snapshot().await;
    assert_eq!(snap_before.counts.dock_badge, 1);
    assert!(snap_before.items[0].banner_shown);

    // User clicks OS notification for bk-ws2.
    let target = NavigationTarget::Session {
        host_id: "local".into(),
        backend_session_id: "bk-ws2".into(),
        workspace_hint: Some("ws-2".into()),
    };
    actor.handle_os_click(target.clone());

    let raw_nav = nav_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ws-2 receives attention_navigate after main closed");
    let delivered: NavigationTarget = serde_json::from_str(&raw_nav).unwrap();
    assert_eq!(delivered, target);

    let snap_after = actor.get_snapshot().await;
    assert_eq!(snap_after.counts.dock_badge, 0);
    assert!(snap_after.items.is_empty());
}

// ---------------------------------------------------------------------------
// Scenario 5: Focused Window A -> switch to Window B (A's blur arrives after
// B's focus) -> DesktopPresenceMap stays focused, phone push stays suppressed.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_05_window_focus_switch_late_blur_keeps_desktop_focused_and_suppresses_push() {
    let (_app, actor, dir) = start_isolated_actor(&["main", "ws-2"]);
    actor.observe_window_focus("main", true);
    actor.observe_window_focus("ws-2", true);
    // Late blur from main arrives AFTER ws-2 gained focus.
    actor.observe_window_focus("main", false);
    actor
        .observe(
            "ws-2".into(),
            "worktrees".into(),
            Some("local:s-active".into()),
            Some(5_000),
        )
        .await;

    let diag = actor.get_diagnostics().await;
    assert_eq!(diag.presence.get("main").map(|p| p.focused), Some(false));
    assert_eq!(diag.presence.get("ws-2").map(|p| p.focused), Some(true));

    // Mirror the exact same multiplexed focus sequence into RemoteGatewayState.
    let state = new_gateway(dir.path());
    state.set_desktop_window_focus("main", true);
    state.set_desktop_window_focus("ws-2", true);
    state.set_desktop_window_focus("main", false);
    assert!(state.desktop_window_focus_suppresses_push());

    let device = MobileDevicePresence {
        device_id: "phone-1".into(),
        foreground: false,
        capture_guard: CaptureGuard::default(),
        last_report_ms: 5_000,
    };
    let decision = arbitrate_mobile_delivery(
        PushKind::Finished,
        false,
        false,
        CaptureGuard::default(),
        &device,
        DesktopPresenceSummary {
            any_focused: diag.presence.values().any(|p| p.focused),
            active_recently: state.desktop_window_focus_suppresses_push(),
            privacy_silence: false,
        },
        &MobilePushPrefs {
            needs_input: true,
            finished_mode: FinishedMode::EveryTurn,
            error_enabled: true,
            loudness: Default::default(),
        },
        Some(90_000),
    );
    assert_eq!(
        decision,
        MobileDeliveryDecision::Suppress {
            reason: SuppressReason::DesktopActive
        }
    );
}

// ---------------------------------------------------------------------------
// Scenario 6: Settings "Send Test Notification" while app is frontmost ->
// present_in_foreground = true (Banner | List | Sound options).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_06_test_notification_while_frontmost_sets_present_in_foreground_true() {
    let (_app, actor, _dir) = start_isolated_actor(&["main"]);
    actor.observe_window_focus("main", true);
    actor
        .observe(
            "main".into(),
            "worktrees".into(),
            Some("local:s1".into()),
            Some(1_000),
        )
        .await;

    // Decision 1-A contract: TestProbe always sets present_in_foreground = true.
    assert!(SystemNoticeKind::TestProbe.always_present_in_foreground());
    let key = AttentionKey::System {
        kind: SystemNoticeKind::TestProbe,
        id: "probe-1".into(),
    };
    let content = NotificationContent::from_banner(
        &key,
        &BannerContent {
            title: "Ferryx notifications are working".into(),
            body: "Test notification".into(),
            target: None,
            prompt_action: None,
        },
        SystemNoticeKind::TestProbe.always_present_in_foreground(),
        true,
    );
    assert!(content.present_in_foreground);
    assert_eq!(content.sound, NotificationSound::System);

    let formatted = format_notification(&DispatchNotificationRequest {
        source: NotificationSource::Test,
        sound: NotificationSound::System,
        ..Default::default()
    });
    assert!(formatted.present_in_foreground);
    assert_eq!(formatted.sound, NotificationSound::System);

    let probe = actor.probe_delivery(true, NotificationSound::System).await;
    let fresh_status = query_fresh_permission_status();
    if !fresh_status.supported {
        assert_eq!(probe.outcome, NotificationProbeOutcome::Unsupported);
        assert!(!probe.test_submitted);
    } else if fresh_status.is_blocked() {
        assert_eq!(probe.outcome, NotificationProbeOutcome::BlockedBySystem);
    } else if fresh_status.needs_permission_request() {
        assert_eq!(probe.outcome, NotificationProbeOutcome::PermissionRequired);
    } else {
        // On headless Linux CI without a notification daemon, `notify_rust` returns Failed;
        // on desktop with a daemon it returns Submitted; either way the probe never hangs.
        assert!(matches!(
            probe.outcome,
            NotificationProbeOutcome::Submitted | NotificationProbeOutcome::Failed
        ));
    }
}

// ---------------------------------------------------------------------------
// Scenario 7: Audio sink fails transiently -> recovers after cooldown on next
// alert; concurrent plays dedupe atomically.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_07_audio_concurrent_dedupe_and_cooldown_recovery() {
    let (_app, actor, dir) = start_isolated_actor(&["main"]);
    let wav_path = dir.path().join("alert.wav");
    std::fs::write(&wav_path, tiny_wav_bytes()).expect("write wav");

    let allow_open = Arc::new(AtomicBool::new(false));
    let open_calls = Arc::new(AtomicUsize::new(0));
    let opener_allow = Arc::clone(&allow_open);
    let opener_calls = Arc::clone(&open_calls);
    actor.set_test_audio_hook(
        Arc::new(move || {
            opener_calls.fetch_add(1, Ordering::SeqCst);
            if opener_allow.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err("transient audio device unavailable".to_string())
            }
        }),
        Duration::from_millis(80),
    );

    // 1. Initial play at real non-zero volume hits transient sink open failure -> NoOutputDevice.
    let failed = actor
        .play_sound(wav_path.clone(), Some(80.0), Some(false))
        .await;
    assert!(!failed.played);
    assert_eq!(failed.reason, Some(PlaySoundReason::NoOutputDevice));
    assert_eq!(open_calls.load(Ordering::SeqCst), 1);

    // 2. Immediate retry inside retry_cooldown stays Unavailable without re-opening sink.
    let throttled = actor
        .play_sound(wav_path.clone(), Some(80.0), Some(true))
        .await;
    assert!(!throttled.played);
    assert_eq!(throttled.reason, Some(PlaySoundReason::NoOutputDevice));
    assert_eq!(open_calls.load(Ordering::SeqCst), 1);

    // 3. Sink becomes healthy and both retry_cooldown (80ms) and DEDUPE_WINDOW (400ms) elapse ->
    // next automatic alert recovers and plays cleanly through the audio worker.
    allow_open.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(450)).await;
    let recovered = actor
        .play_sound(wav_path.clone(), Some(80.0), Some(false))
        .await;
    assert!(
        recovered.played,
        "expected cooldown recovery: {recovered:?}"
    );
    assert!(recovered.reason.is_none());
    assert_eq!(open_calls.load(Ordering::SeqCst), 2);

    // 4. Outside DEDUPE_WINDOW, concurrent automatic plays at Some(80.0) dedupe atomically:
    // exactly one plays on the ready worker sink and the other two return Deduped.
    tokio::time::sleep(Duration::from_millis(450)).await;
    let (r1, r2, r3) = tokio::join!(
        actor.play_sound(wav_path.clone(), Some(80.0), Some(false)),
        actor.play_sound(wav_path.clone(), Some(80.0), Some(false)),
        actor.play_sound(wav_path.clone(), Some(80.0), Some(false)),
    );
    let results = [r1, r2, r3];
    let deduped_count = results
        .iter()
        .filter(|r| r.reason == Some(PlaySoundReason::Deduped))
        .count();
    let played_count = results.iter().filter(|r| r.played).count();
    assert_eq!(
        deduped_count, 2,
        "concurrent automatic plays must dedupe atomically: {results:?}"
    );
    assert_eq!(
        played_count, 1,
        "exactly one play must succeed: {results:?}"
    );
    assert_eq!(open_calls.load(Ordering::SeqCst), 2);

    // 5. Forced preview bypasses dedupe cleanly inside the 400ms window.
    let forced = actor
        .play_sound(wav_path.clone(), Some(80.0), Some(true))
        .await;
    assert!(forced.played);

    // 6. Validation errors return structured reasons without panicking.
    let missing = actor
        .play_sound(dir.path().join("missing.wav"), Some(80.0), Some(true))
        .await;
    assert_eq!(missing.reason, Some(PlaySoundReason::NotFound));

    let bad_ext = dir.path().join("bad.aac");
    std::fs::write(&bad_ext, b"aac").unwrap();
    let unsupported = actor.play_sound(bad_ext, Some(80.0), Some(true)).await;
    assert_eq!(unsupported.reason, Some(PlaySoundReason::UnsupportedFormat));

    let corrupt_wav = dir.path().join("corrupt.wav");
    std::fs::write(&corrupt_wav, b"not-a-wav").unwrap();
    let decode_failed = actor.play_sound(corrupt_wav, Some(80.0), Some(true)).await;
    assert_eq!(decode_failed.reason, Some(PlaySoundReason::DecodeFailed));
}

// ---------------------------------------------------------------------------
// Scenario 8: Desktop acks episode -> desktop banner withdrawn + mobile batch
// entry cancelled / kind: "clear" sealed push sent.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_08_desktop_ack_withdraws_banner_cancels_batch_and_seals_clear_push() {
    // 8a. Full seam: RemoteGatewayState (with MockApns + paired & sealed iOS device)
    //     + DesktopNotificationActor managing RemoteGatewayManager.
    let dir = tempfile::TempDir::new().unwrap();
    let state = new_gateway(dir.path());
    let mut mock_apns = MockApnsServer::start().await;
    mock_apns.install(&state);
    let token = "a".repeat(64);
    let _dev_id = register_sealed_apns_device(&state, "Phone", &token);

    let (_app, desktop_actor, _actor_dir) =
        start_isolated_actor_with_gateway(&["main"], Some(Arc::clone(&state)));
    desktop_actor.observe_window_focus("main", false);

    // First finished session opens the 30s batch window and emits a sealed alert push to MockApns.
    let frame_1 = serde_json::json!({
        "type": "panel.session",
        "sessionRef": "local:s-ack-1",
        "session": {
            "sessionRef": "local:s-ack-1",
            "episodeId": "ep-ack-1",
            "updatedAtMs": 1_000,
            "turnDurationMs": 90_000,
            "attention": {
                "group": "unread",
                "axes": {
                    "demand": "none",
                    "activity": "stopped",
                    "completion": "reported",
                    "read": "unread",
                    "ownership": "owner"
                }
            }
        }
    });
    assert_eq!(state.handle_panel_frame(&frame_1).await, 1);

    let first_send = mock_apns
        .recv_timeout(Duration::from_secs(2))
        .await
        .expect("MockApns receives first sealed alert push");
    assert_eq!(first_send.token, token);
    assert_eq!(first_send.push_type.as_deref(), Some("alert"));
    let first_env: SealedEnvelope =
        serde_json::from_value(first_send.payload["envelope"].clone()).unwrap();
    assert_eq!(first_env.kind, "finished");

    // Second finished session arrives inside the 30s batch window -> held, 0 immediate APNs sends.
    let frame_2 = serde_json::json!({
        "type": "panel.session",
        "sessionRef": "local:s-ack-2",
        "session": {
            "sessionRef": "local:s-ack-2",
            "episodeId": "ep-ack-2",
            "updatedAtMs": 1_001,
            "turnDurationMs": 90_000,
            "attention": {
                "group": "unread",
                "axes": {
                    "demand": "none",
                    "activity": "stopped",
                    "completion": "reported",
                    "read": "unread",
                    "ownership": "owner"
                }
            }
        }
    });
    assert_eq!(state.handle_panel_frame(&frame_2).await, 0);
    assert!(mock_apns.drain().is_empty());

    // Populate matching desktop attention items on DesktopNotificationActor (unfocused -> active + banner_shown).
    for (seq, sid, ep) in [(1u64, "s-ack-1", "ep-ack-1"), (2u64, "s-ack-2", "ep-ack-2")] {
        desktop_actor.ingest_remote_event(DaemonRemoteEvent {
            event: DAEMON_EVENT_AGENT_ATTENTION_DELTA.into(),
            payload: serde_json::json!({
                "sequence": seq,
                "sessionId": sid,
                "state": "blocked",
                "stateSource": "provider",
                "agent": "Claude",
                "episodeId": ep,
                "kind": "approval",
                "read": false
            }),
        });
    }
    let before_ack = desktop_actor.get_snapshot().await;
    assert_eq!(before_ack.counts.dock_badge, 2);
    assert!(before_ack.items.iter().all(|item| item.banner_shown));

    // Desktop acks s-ack-2 (cancelling its held batch entry) and s-ack-1 (triggering real sealed `clear`).
    let key_2 = AttentionKey::Session {
        host_id: "local".into(),
        backend_session_id: "s-ack-2".into(),
    };
    let key_1 = AttentionKey::Session {
        host_id: "local".into(),
        backend_session_id: "s-ack-1".into(),
    };
    desktop_actor
        .dispatch_action(AttentionAction::Acknowledge { key: key_2 })
        .await;
    desktop_actor
        .dispatch_action(AttentionAction::Acknowledge { key: key_1 })
        .await;

    let after_ack = desktop_actor.get_snapshot().await;
    assert_eq!(after_ack.counts.dock_badge, 0);
    assert!(after_ack.items.is_empty());

    let clear_send = mock_apns
        .recv_timeout(Duration::from_secs(2))
        .await
        .expect("DesktopNotificationActor ack triggers real sealed kind=clear APNs push");
    let master_key = decode_key_b64(TEST_SEAL_KEY_B64).unwrap();
    let expected_skey = opaque_structural_key(
        &master_key,
        &structural_key("finished", "local:s-ack-1", "finished"),
    );
    assert_eq!(clear_send.token, token);
    assert_eq!(clear_send.push_type.as_deref(), Some("background"));
    assert!(clear_send.payload["aps"].get("alert").is_none());
    assert_eq!(clear_send.payload["aps"]["content-available"], 1);
    assert!(
        clear_send.payload["aps"].get("mutable-content").is_none(),
        "background clear push must not set mutable-content"
    );
    assert_eq!(clear_send.payload["aps"]["thread-id"], expected_skey);

    let clear_env: SealedEnvelope =
        serde_json::from_value(clear_send.payload["envelope"].clone()).unwrap();
    assert_eq!(clear_env.kind, "clear");
    assert_eq!(clear_env.structural_key, expected_skey);
    assert_eq!(first_env.structural_key, expected_skey);
    let mut ledger = SeqLedger::new();
    let first_pt = unseal_with_ledger(&master_key, &first_env, &mut ledger).unwrap();
    assert!(std::str::from_utf8(&first_pt).unwrap().contains("finished"));
    let clear_pt = unseal_with_ledger(&master_key, &clear_env, &mut ledger).unwrap();
    assert_eq!(
        std::str::from_utf8(&clear_pt).unwrap(),
        r#"{"state":"clear"}"#
    );

    // 8b. Deterministic virtual-clock verification on `state.push_actor()` that a held
    //     30s batch entry is cancelled on desktop ack (`flush_alert_batch` at t0 + 31s emits 0).
    let push_actor = state.push_actor();
    let t0 = Instant::now() + Duration::from_secs(40);
    assert_eq!(
        push_actor
            .dispatch_attention(
                &state,
                AttentionEdge {
                    session_ref: "local:s-batch-1".into(),
                    episode_id: "ep-batch-1".into(),
                    kind: AlertKind::Finished,
                    turn_duration_ms: Some(90_000),
                },
                t0,
            )
            .await,
        1
    );
    let batch_first = mock_apns
        .recv_timeout(Duration::from_secs(2))
        .await
        .expect("initial batch window opener delivered");
    assert_eq!(batch_first.payload["envelope"]["kind"], "finished");

    // Held entry inside 30s batch window:
    assert_eq!(
        push_actor
            .dispatch_attention(
                &state,
                AttentionEdge {
                    session_ref: "local:s-batch-held".into(),
                    episode_id: "ep-batch-2".into(),
                    kind: AlertKind::Finished,
                    turn_duration_ms: Some(90_000),
                },
                t0 + Duration::from_millis(500),
            )
            .await,
        0
    );
    assert_eq!(
        push_actor
            .acknowledge_session(&state, "local:s-batch-held", true)
            .await,
        0
    );
    assert_eq!(
        push_actor
            .flush_alert_batch(
                &state,
                &format!("apns:{token}"),
                t0 + Duration::from_secs(31)
            )
            .await,
        0
    );
    assert!(mock_apns.drain().is_empty());
}

// ---------------------------------------------------------------------------
// Scenario 9: CaptureGuard (screen_captured or privacy_silence) active ->
// suppresses ALL 4 push paths (Decision, Attention, GoalReport, ChatReply).
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_09_capture_guard_suppresses_all_four_push_paths() {
    let device_ok = MobileDevicePresence {
        device_id: "ios-guard".into(),
        foreground: false,
        capture_guard: CaptureGuard::default(),
        last_report_ms: 1_000,
    };
    let prefs = MobilePushPrefs {
        needs_input: true,
        finished_mode: FinishedMode::EveryTurn,
        error_enabled: true,
        loudness: Default::default(),
    };

    for (guard, expected_reason) in [
        (
            CaptureGuard {
                screen_captured: true,
                privacy_silence: false,
            },
            SuppressReason::ScreenCaptured,
        ),
        (
            CaptureGuard {
                screen_captured: false,
                privacy_silence: true,
            },
            SuppressReason::PrivacySilence,
        ),
    ] {
        for kind in [
            PushKind::Decision,
            PushKind::Finished,
            PushKind::Error,
            PushKind::GoalReport,
            PushKind::ChatReply,
        ] {
            let decision = arbitrate_mobile_delivery(
                kind,
                false,
                false,
                guard,
                &device_ok,
                DesktopPresenceSummary::default(),
                &prefs,
                Some(90_000),
            );
            assert_eq!(
                decision,
                MobileDeliveryDecision::Suppress {
                    reason: expected_reason
                },
                "expected {kind:?} to be suppressed by {expected_reason:?}"
            );
        }
    }

    // Wire all 4 paths through RemoteGatewayState + MockApns + sealed iOS device + PushActor:
    // first prove all 4 paths deliver when CaptureGuard is inactive, then prove CaptureGuard
    // suppresses all 4 paths specifically (not because APNs is unconfigured).
    let dir = tempfile::TempDir::new().unwrap();
    let state = new_gateway(dir.path());
    let mut mock_apns = MockApnsServer::start().await;
    mock_apns.install(&state);
    let token = "b".repeat(64);
    let dev_id = register_sealed_apns_device_with_scope(
        &state,
        "GuardedPhone",
        &token,
        DeviceAccessScope::Machine,
    );
    let actor = state.push_actor();
    let now = Instant::now();
    // Machine-scoped device sees paired-host / machine-owned sessions (`://` host ref) as well
    // as supervisor GoalReport and ChatReply pushes (H14).
    const MACHINE_SESSION_REF: &str = "https://relay.ferryx.dev/host/m1:s1";

    state.set_panel_presence(&dev_id, false, GatewayCaptureGuard::default());
    assert_eq!(
        actor
            .dispatch_decision(
                &state,
                &[MACHINE_SESSION_REF.into()],
                "ep-d-open".into(),
                now
            )
            .await,
        1
    );
    assert_eq!(
        actor
            .dispatch_attention(
                &state,
                AttentionEdge {
                    session_ref: MACHINE_SESSION_REF.into(),
                    episode_id: "ep-a-open".into(),
                    kind: AlertKind::Finished,
                    turn_duration_ms: Some(90_000),
                },
                now,
            )
            .await,
        1
    );
    assert_eq!(
        actor
            .dispatch_goal_report(
                &state,
                &ReportNotice {
                    goal_id: "g-open".into(),
                    state: ferryx_hub::supervisor::RunState::Completed,
                    title: "Goal done".into(),
                },
                &ReportPush {
                    title: "Goal done".into(),
                    body: "Report".into(),
                    url: "/?panel=goal",
                },
                now,
            )
            .await,
        1
    );
    assert_eq!(
        actor
            .dispatch_chat_reply(
                &state,
                &ChatReplyPush {
                    thread_id: "thr-open".into(),
                    title: "Supervisor replied",
                    body: "Done".into(),
                    url: "/?panel=chat&thread=thr-open".into(),
                    turn: Duration::from_secs(90),
                },
                now,
            )
            .await,
        1
    );
    assert_eq!(
        mock_apns.drain().len(),
        4,
        "all 4 push paths must deliver when CaptureGuard is inactive"
    );

    // Enable CaptureGuard (screen_captured, then privacy_silence) -> all 4 paths suppressed!
    for (screen_captured, privacy_silence, suffix) in
        [(true, false, "screen"), (false, true, "privacy")]
    {
        state.set_panel_presence(
            &dev_id,
            false,
            GatewayCaptureGuard::from_report(Some(screen_captured), Some(privacy_silence)),
        );
        assert_eq!(
            actor
                .dispatch_decision(
                    &state,
                    &[MACHINE_SESSION_REF.into()],
                    format!("ep-d-{suffix}"),
                    now
                )
                .await,
            0
        );
        assert_eq!(
            actor
                .dispatch_attention(
                    &state,
                    AttentionEdge {
                        session_ref: MACHINE_SESSION_REF.into(),
                        episode_id: format!("ep-a-{suffix}"),
                        kind: AlertKind::Error,
                        turn_duration_ms: Some(90_000),
                    },
                    now + Duration::from_secs(35),
                )
                .await,
            0
        );
        assert_eq!(
            actor
                .dispatch_goal_report(
                    &state,
                    &ReportNotice {
                        goal_id: format!("g-{suffix}"),
                        state: ferryx_hub::supervisor::RunState::Completed,
                        title: "Goal done".into(),
                    },
                    &ReportPush {
                        title: "Goal done".into(),
                        body: "Report".into(),
                        url: "/?panel=goal",
                    },
                    now,
                )
                .await,
            0
        );
        assert_eq!(
            actor
                .dispatch_chat_reply(
                    &state,
                    &ChatReplyPush {
                        thread_id: format!("thr-{suffix}"),
                        title: "Supervisor replied",
                        body: "Done".into(),
                        url: "/?panel=chat&thread=thr-guarded".into(),
                        turn: Duration::from_secs(90),
                    },
                    now,
                )
                .await,
            0
        );
        assert!(
            mock_apns.drain().is_empty(),
            "CaptureGuard ({suffix}) must suppress all 4 APNs deliveries"
        );
    }
}

// ---------------------------------------------------------------------------
// Scenario 10: Dock badge scope (Decision 2-A): Terminal + BrowserApproval
// increment Dock badge; Mail affects Dock badge ONLY when includeMailInDockBadge == true.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_10_dock_badge_scope_terminal_browser_approval_and_mail_toggle() {
    let (_app, actor, _dir) = start_isolated_actor(&["main"]);
    actor.observe_window_focus("main", false);

    // 1. Terminal NeedsYou -> dock_badge == 1.
    actor.ingest_remote_event(DaemonRemoteEvent {
        event: DAEMON_EVENT_AGENT_ATTENTION_DELTA.into(),
        payload: serde_json::json!({
            "sequence": 1,
            "sessionId": "bk-term",
            "state": "blocked",
            "stateSource": "provider",
            "agent": "Claude",
            "episodeId": "ep-term",
            "kind": "approval",
            "read": false
        }),
    });
    assert_eq!(actor.get_snapshot().await.counts.dock_badge, 1);

    // 2. BrowserApproval -> dock_badge == 2.
    actor.sync_browser_approvals(&[BrowserApprovalAlert {
        id: "ba-1".into(),
        title: "Browser approval".into(),
        body: "Allow origin".into(),
    }]);
    let after_browser = actor.get_snapshot().await;
    assert_eq!(after_browser.counts.dock_badge, 2);
    assert_eq!(after_browser.counts.worktrees_badge, 1);

    // 3. Mail arrives with includeMailInDockBadge == false (default) -> mail_badge == 1, dock_badge stays 2.
    actor
        .submit_mail_alert(
            "acc-1".into(),
            "mail-1".into(),
            "Alice".into(),
            "Review ready".into(),
            Some(NotificationSound::Silent),
        )
        .await;
    let after_mail_off = actor.get_snapshot().await;
    assert_eq!(after_mail_off.counts.mail_badge, 1);
    assert_eq!(after_mail_off.counts.dock_badge, 2);

    // 4. Enable includeMailInDockBadge -> dock_badge == 3.
    let mut settings = actor.get_settings().await;
    settings.include_mail_in_dock_badge = true;
    actor.set_settings(settings.clone()).await.unwrap();
    assert_eq!(actor.get_snapshot().await.counts.dock_badge, 3);

    // 5. Disable includeMailInDockBadge -> dock_badge returns to 2.
    settings.include_mail_in_dock_badge = false;
    actor.set_settings(settings).await.unwrap();
    assert_eq!(actor.get_snapshot().await.counts.dock_badge, 2);
}

// ---------------------------------------------------------------------------
// Scenario 11: Cold-start / panel.resync seeding, MCP click originating key,
// and relay-URL SessionRef::parse round-trip.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn scenario_11_cold_seed_mcp_click_key_isolation_and_relay_url_session_ref() {
    let (app, actor, _dir) = start_isolated_actor(&["main"]);
    let handle = app.handle();
    mark_window_navigation_ready(handle, "main");
    let main = app.get_webview_window("main").expect("main alive");
    let (nav_tx, nav_rx) = std::sync::mpsc::channel();
    main.listen(ATTENTION_NAVIGATE_EVENT, move |ev| {
        let _ = nav_tx.send(ev.payload().to_string());
    });

    // 1. Cold-start / resync panel seed with a relay-URL host ID populates active attention.
    let relay_host = "https://relay.ferryx.dev/host/abc-123";
    let relay_ref = format!("{relay_host}:sess-1");
    actor.ingest_panel_fallback(serde_json::json!({
        "sessions": [
            {
                "sessionRef": relay_ref,
                "state": "blocked",
                "agent": "Claude",
                "workspaceId": "ws-relay",
                "episodeId": "ep-relay-1",
                "attention": {
                    "axes": {
                        "demand": "approval",
                        "activity": "stopped",
                        "completion": "none",
                        "read": "unread",
                        "ownership": "owner"
                    }
                }
            }
        ]
    }));
    let seeded = actor.get_snapshot().await;
    assert_eq!(seeded.counts.dock_badge, 1);
    assert_eq!(
        seeded.items[0].key,
        AttentionKey::Session {
            host_id: relay_host.into(),
            backend_session_id: "sess-1".into(),
        }
    );

    // Clicking a SupervisorDecision for the relay URL acks the exact relay Session key.
    actor.handle_os_click(NavigationTarget::SupervisorDecision {
        session_ref: relay_ref.clone(),
        prompt_id: "p-relay".into(),
    });
    let _ = nav_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("relay SupervisorDecision navigation delivered");
    assert_eq!(actor.get_snapshot().await.counts.dock_badge, 0);

    // 2. MCP notification targeting a local session with an unrelated active agent prompt:
    // clicking the MCP notification acks ONLY System::Mcp, never the agent prompt, while still
    // navigating to NavigationTarget::Session.
    actor.ingest_remote_event(DaemonRemoteEvent {
        event: DAEMON_EVENT_AGENT_ATTENTION_DELTA.into(),
        payload: serde_json::json!({
            "sequence": 10,
            "sessionId": "bk-busy",
            "state": "blocked",
            "stateSource": "provider",
            "agent": "Claude",
            "episodeId": "ep-busy",
            "kind": "approval",
            "read": false
        }),
    });
    assert_eq!(actor.get_snapshot().await.counts.dock_badge, 1);

    let session_nav = NavigationTarget::Session {
        host_id: "local".into(),
        backend_session_id: "bk-busy".into(),
        workspace_hint: Some("ws-1".into()),
    };
    let submitted = actor
        .submit_system_notice_checked(
            SystemNoticeKind::Mcp,
            "mcp-e2e-1".into(),
            "Build finished".into(),
            "All green".into(),
            Some(session_nav.clone()),
        )
        .await;
    assert!(submitted);

    let mcp_key = AttentionKey::System {
        kind: SystemNoticeKind::Mcp,
        id: "mcp-e2e-1".into(),
    };
    actor.handle_os_click(NotificationActivation::new(
        session_nav.clone(),
        Some(mcp_key.clone()),
    ));
    let delivered_raw = nav_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("MCP click navigates to session");
    let delivered: NavigationTarget = serde_json::from_str(&delivered_raw).unwrap();
    assert_eq!(delivered, session_nav);

    let after_mcp_click = actor.get_snapshot().await;
    assert_eq!(
        after_mcp_click.counts.dock_badge, 1,
        "unrelated agent prompt must remain unacked after MCP click"
    );
    assert!(
        after_mcp_click.items.iter().any(|item| item.key
            == AttentionKey::Session {
                host_id: "local".into(),
                backend_session_id: "bk-busy".into(),
            }),
        "agent prompt must still be active"
    );
    assert!(
        !after_mcp_click.items.iter().any(|item| item.key == mcp_key),
        "MCP notice must be acknowledged and removed"
    );

    // 3. Checked MCP submission returns false when privacy_silence or enabled=false suppresses it.
    let mut settings = actor.get_settings().await;
    settings.privacy_silence = true;
    actor.set_settings(settings).await.unwrap();
    let suppressed = actor
        .submit_system_notice_checked(
            SystemNoticeKind::Mcp,
            "mcp-e2e-silenced".into(),
            "Suppressed".into(),
            "Should not submit".into(),
            None,
        )
        .await;
    assert!(!suppressed);
}
