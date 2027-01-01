//! Target-host RD agent automation service (`remoteDesktopAgentV1`).
//!
//! Owns:
//! - Host policy enforcement (`enabled`, `allow_agent_control`, `allow_input`, `allow_clipboard`)
//! - Exclusive single-driver lease (`DEFAULT_LEASE_TTL_SECS = 30`, auto-release on expiry/kick)
//! - Human handoff state machine (`RequestHelp` -> immediate `ReleaseAll` -> blocks mutations
//!   with `RD_HANDOFF_ACTIVE` until resolved)
//! - Warm idle-TTL (60 s) loopback `ManagedRdAgentSession` into `RemoteDesktopHost` (supporting
//!   both in-process `HostServer` and the Windows LocalSystem `WinSta0\Winlogon` worker)
//! - Bounded secret-free audit log (never logs typed text, clipboard contents, or pixels)

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use ferryx_daemon_protocol::protocol::{
    RdAgentCropRect, RdAgentInputAction, RdAgentLeaseSummary, RdAgentMouseButton, RdAgentOp,
    RdAgentScreenshotFormat, RdHandoffRecord, RdHandoffStatus,
};
use ferryx_rd_app::agent_error::{AgentFailure, AgentSurface};
use ferryx_rd_app::agent_input::{
    encode_nv12_screenshot_with_options, AgentAction, CropRect, InputStateTracker, MouseButton,
    ScreenshotFormat, ScreenshotOptions, DEFAULT_SCREENSHOT_MAX_EDGE,
};
use ferryx_rd_app::agent_server::{
    execute_agent_actions_async, release_all_inputs, ActionDispatchError, AgentServerBackend,
};
use ferryx_rd_app::agent_session::ManagedRdAgentSession;
use ferryx_rd_app::PairingRecord;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{RdError, RdEventSink, RemoteDesktopHost, HANDOFF_CHANGED_EVENT, STATE_CHANGED_EVENT};

pub const DEFAULT_LEASE_TTL_SECS: u64 = 30;
pub const MAX_LEASE_TTL_SECS: u64 = 300;
pub const IDLE_SESSION_TTL: Duration = Duration::from_secs(60);
const MAX_AUDIT_ENTRIES: usize = 256;
const MAX_HANDOFF_REASON_BYTES: usize = 512;

/// Caller identity attached to one RD agent request (local CLI/MCP or paired host).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdAgentCaller {
    pub controller_id: String,
    pub controller_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_machine_id: Option<String>,
}

/// Wire body for `POST /api/v1/remote-desktop/agent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdAgentHttpRequest {
    pub controller_id: String,
    pub controller_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_machine_id: Option<String>,
    pub op: RdAgentOp,
}

/// Secret-free audit record for one RD agent operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdAgentAuditEntry {
    pub timestamp_ms: u64,
    pub controller_id: String,
    pub controller_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_machine_id: Option<String>,
    pub op: String,
    pub outcome: String,
}

#[derive(Debug, Clone)]
struct ActiveLease {
    controller_id: String,
    label: String,
    source_machine_id: Option<String>,
    token: String,
    claimed_at_ms: u64,
    ttl: Duration,
    expires_at: Instant,
    expires_at_ms: u64,
}

impl ActiveLease {
    fn summary(&self) -> RdAgentLeaseSummary {
        RdAgentLeaseSummary {
            controller_id: self.controller_id.clone(),
            label: self.label.clone(),
            source_machine_id: self.source_machine_id.clone(),
            claimed_at_ms: self.claimed_at_ms,
            expires_at_ms: self.expires_at_ms,
        }
    }
}

pub(crate) struct WarmSession {
    managed: Option<Arc<ManagedRdAgentSession>>,
    backend: Arc<dyn AgentServerBackend>,
    last_used: Instant,
}

pub struct RdAgentService {
    sink: Arc<RwLock<Option<RdEventSink>>>,
    lease: Mutex<Option<ActiveLease>>,
    handoff: Mutex<Option<RdHandoffRecord>>,
    warm: Mutex<Option<WarmSession>>,
    connect_lock: Mutex<()>,
    kick_generation: AtomicU64,
    watchdog_started: AtomicBool,
    input_state: tokio::sync::Mutex<(InputStateTracker, (f32, f32))>,
    audit: Mutex<VecDeque<RdAgentAuditEntry>>,
    #[cfg(any(test, feature = "test-support"))]
    test_backend: Mutex<Option<Arc<dyn AgentServerBackend>>>,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Keeps the structured part of `failure`. Its `next` steps name the standalone server's
/// `remote_*` tools; the `ferryx-rd` server has the same tools as `rd_*`.
fn input_error(code: &'static str, failure: AgentFailure) -> RdError {
    let mut body = failure.body(AgentSurface::Mcp);
    for step in &mut body.next {
        if let Some(tool) = step.strip_prefix("remote_") {
            *step = format!("rd_{tool}");
        }
    }
    let details = match json!(body) {
        Value::Object(details) => Some(details),
        _ => None,
    };
    RdError {
        details,
        ..RdError::new(code, failure)
    }
}

fn convert_button(button: RdAgentMouseButton) -> MouseButton {
    match button {
        RdAgentMouseButton::Left => MouseButton::Left,
        RdAgentMouseButton::Right => MouseButton::Right,
        RdAgentMouseButton::Middle => MouseButton::Middle,
    }
}

fn convert_action(action: RdAgentInputAction) -> AgentAction {
    match action {
        RdAgentInputAction::MouseMove { x, y, normalized } => {
            AgentAction::MouseMove { x, y, normalized }
        }
        RdAgentInputAction::MouseDown { button } => AgentAction::MouseDown {
            button: convert_button(button),
        },
        RdAgentInputAction::MouseUp { button } => AgentAction::MouseUp {
            button: convert_button(button),
        },
        RdAgentInputAction::Click {
            x,
            y,
            button,
            count,
            normalized,
        } => AgentAction::Click {
            x,
            y,
            button: convert_button(button),
            count,
            normalized,
        },
        RdAgentInputAction::Drag {
            start_x,
            start_y,
            end_x,
            end_y,
            button,
            steps,
            duration_ms,
            normalized,
        } => AgentAction::Drag {
            start_x,
            start_y,
            end_x,
            end_y,
            button: convert_button(button),
            steps,
            duration_ms,
            normalized,
        },
        RdAgentInputAction::Scroll {
            dx,
            dy,
            x,
            y,
            normalized,
        } => AgentAction::Scroll {
            dx,
            dy,
            x,
            y,
            normalized,
        },
        RdAgentInputAction::KeyDown { key } => AgentAction::KeyDown { key },
        RdAgentInputAction::KeyUp { key } => AgentAction::KeyUp { key },
        RdAgentInputAction::KeyPress { key, hold_ms } => AgentAction::KeyPress { key, hold_ms },
        RdAgentInputAction::Hotkey { keys } => AgentAction::Hotkey { keys },
        RdAgentInputAction::TypeText {
            text,
            delay_ms,
            paste_mode,
        } => AgentAction::TypeText {
            text,
            delay_ms,
            paste_mode,
        },
        RdAgentInputAction::ReleaseAll => AgentAction::ReleaseAll,
    }
}

fn convert_format(format: RdAgentScreenshotFormat) -> ScreenshotFormat {
    match format {
        RdAgentScreenshotFormat::Png => ScreenshotFormat::Png,
        RdAgentScreenshotFormat::Jpeg => ScreenshotFormat::Jpeg,
    }
}

fn convert_crop(crop: RdAgentCropRect) -> CropRect {
    CropRect {
        x: crop.x,
        y: crop.y,
        width: crop.width,
        height: crop.height,
        normalized: crop.normalized,
    }
}

impl RdAgentService {
    pub fn new(sink: Arc<RwLock<Option<RdEventSink>>>) -> Self {
        Self {
            sink,
            lease: Mutex::new(None),
            handoff: Mutex::new(None),
            warm: Mutex::new(None),
            connect_lock: Mutex::new(()),
            kick_generation: AtomicU64::new(0),
            watchdog_started: AtomicBool::new(false),
            input_state: tokio::sync::Mutex::new((InputStateTracker::default(), (0.5, 0.5))),
            audit: Mutex::new(VecDeque::with_capacity(MAX_AUDIT_ENTRIES)),
            #[cfg(any(test, feature = "test-support"))]
            test_backend: Mutex::new(None),
        }
    }

    fn ensure_watchdog(self: &Arc<Self>) {
        if self
            .watchdog_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(svc) = weak.upgrade() else {
                    break;
                };
                if svc.prune_expired_lease() {
                    svc.release_tracked_inputs_if_connected().await;
                }
                svc.prune_idle_session_async().await;
            }
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_backend(&self, backend: Option<Arc<dyn AgentServerBackend>>) {
        *self.test_backend.lock() = backend;
        self.teardown_warm_session();
    }

    fn emit(&self, event: &str, payload: Value) {
        if let Some(sink) = self.sink.read().clone() {
            sink(event, payload);
        }
    }

    fn record_audit(&self, caller: &RdAgentCaller, op: &str, outcome: &str) {
        let mut audit = self.audit.lock();
        if audit.len() >= MAX_AUDIT_ENTRIES {
            audit.pop_front();
        }
        audit.push_back(RdAgentAuditEntry {
            timestamp_ms: now_unix_ms(),
            controller_id: caller.controller_id.clone(),
            controller_label: caller.controller_label.clone(),
            source_machine_id: caller.source_machine_id.clone(),
            op: op.to_owned(),
            outcome: outcome.to_owned(),
        });
    }

    pub fn audit_entries(&self) -> Vec<RdAgentAuditEntry> {
        self.audit.lock().iter().cloned().collect()
    }

    /// Reaps an expired lease (returning `true` if one expired so held inputs can be released).
    fn prune_expired_lease(&self) -> bool {
        let mut lease = self.lease.lock();
        if lease
            .as_ref()
            .is_some_and(|active| Instant::now() >= active.expires_at)
        {
            *lease = None;
            drop(lease);
            self.emit(STATE_CHANGED_EVENT, json!({}));
            return true;
        }
        false
    }

    /// Drops an idle warm session once it exceeds [`IDLE_SESSION_TTL`].
    pub fn prune_idle_session(&self) {
        let expired = self.take_idle_session(false);
        if let Some(mut session) = expired {
            if let Some(managed) = session.managed.take() {
                managed.shutdown();
            }
        }
    }

    async fn prune_idle_session_async(&self) {
        let expired = self.take_idle_session(true);
        if let Some(mut session) = expired {
            if let Some(managed) = session.managed.take() {
                let _ = ferryx_foundation::task::spawn_blocking(move || managed.shutdown()).await;
            }
        }
    }

    fn take_idle_session(&self, respect_active_lease: bool) -> Option<WarmSession> {
        if respect_active_lease && self.lease.lock().is_some() {
            let mut warm = self.warm.lock();
            if warm.as_ref().is_some_and(|w| !w.backend.is_session_alive()) {
                return warm.take();
            }
            return None;
        }
        let mut warm = self.warm.lock();
        if warm.as_ref().is_some_and(|w| {
            w.last_used.elapsed() >= IDLE_SESSION_TTL || !w.backend.is_session_alive()
        }) {
            warm.take()
        } else {
            None
        }
    }

    pub fn active_lease_summary(&self) -> Option<RdAgentLeaseSummary> {
        self.prune_expired_lease();
        self.lease.lock().as_ref().map(ActiveLease::summary)
    }

    pub fn current_handoff(&self) -> Option<RdHandoffRecord> {
        self.handoff.lock().clone()
    }

    fn teardown_warm_session(&self) {
        let old = self.warm.lock().take();
        if let Some(mut session) = old {
            if let Some(managed) = session.managed.take() {
                managed.shutdown();
            }
        }
    }

    async fn teardown_warm_session_async(&self) {
        let old = self.warm.lock().take();
        if let Some(mut session) = old {
            if let Some(managed) = session.managed.take() {
                let _ = ferryx_foundation::task::spawn_blocking(move || managed.shutdown()).await;
            }
        }
    }

    async fn release_tracked_inputs_if_connected(&self) {
        let backend = self.warm.lock().as_ref().map(|w| Arc::clone(&w.backend));
        let Some(backend) = backend else {
            let mut state = self.input_state.lock().await;
            state.0.clear();
            return;
        };
        let mut state = self.input_state.lock().await;
        let (tracker, pos) = &mut *state;
        let events = tracker.release_all(pos.0, pos.1);
        let _ = ferryx_foundation::task::spawn_blocking(move || {
            for event in events {
                let _ = backend.send_input_event(event);
            }
        })
        .await;
    }

    /// Phase 1 of emergency stop (non-blocking, safe under host settings lock):
    /// invalidates in-flight connects, drops any active lease, and extracts the warm session.
    pub(crate) fn begin_kick_sync(&self) -> Option<WarmSession> {
        self.kick_generation.fetch_add(1, Ordering::SeqCst);
        let dropped_lease = self.lease.lock().take().is_some();
        let old = self.warm.lock().take();
        if dropped_lease {
            self.emit(STATE_CHANGED_EVENT, json!({}));
        }
        old
    }

    /// Phase 2 of emergency stop (may block on TCP reset & thread join; call outside host lock).
    /// Always sends `InputEventType::Reset` even if `input_state` is locked mid-action.
    pub(crate) fn finish_kick_sync(&self, old: Option<WarmSession>) {
        if let Some(mut session) = old {
            if let Ok(mut state) = self.input_state.try_lock() {
                let (tracker, pos) = &mut *state;
                let _ = release_all_inputs(session.backend.as_ref(), tracker, *pos);
            } else {
                let _ = session
                    .backend
                    .send_input_event(ferryx_rd_proto::InputEvent {
                        event_type: ferryx_rd_proto::InputEventType::Reset,
                        x: 0.5,
                        y: 0.5,
                        key_code: 0,
                        modifiers: ferryx_rd_proto::Modifiers::empty(),
                        scroll_dx: 0.0,
                        scroll_dy: 0.0,
                    });
            }
            if let Some(managed) = session.managed.take() {
                managed.shutdown();
            }
        }
    }

    /// Emergency stop: releases all held keys/buttons, drops any driver lease, and disconnects the
    /// warm loopback agent session immediately.
    pub fn kick_sync(&self) {
        let old = self.begin_kick_sync();
        self.finish_kick_sync(old);
    }

    /// Resolves a pending human handoff from the desktop UI or an authorized caller.
    pub fn resolve_handoff(
        &self,
        request_id: Option<&str>,
        outcome: Option<&str>,
        resolved_by: &str,
    ) -> Result<RdHandoffRecord, RdError> {
        let status = match outcome.unwrap_or("completed").to_ascii_lowercase().as_str() {
            "completed" | "done" => RdHandoffStatus::Completed,
            "cancelled" | "canceled" => RdHandoffStatus::Cancelled,
            other => {
                return Err(RdError::new(
                    "INVALID_REQUEST",
                    format!(
                        "unsupported handoff outcome `{other}`; expected completed or cancelled"
                    ),
                ))
            }
        };
        let mut guard = self.handoff.lock();
        let Some(record) = guard.as_mut() else {
            return Err(RdError::new(
                "RD_NOT_FOUND",
                "no remote desktop handoff is pending",
            ));
        };
        if let Some(expected) = request_id.filter(|id| !id.trim().is_empty()) {
            if record.request_id != expected {
                return Err(RdError::new(
                    "RD_NOT_FOUND",
                    format!("remote desktop handoff `{expected}` is not active"),
                ));
            }
        }
        if record.status != RdHandoffStatus::Pending {
            return Ok(record.clone());
        }
        record.status = status;
        record.updated_at_ms = now_unix_ms();
        record.resolved_by = Some(resolved_by.to_owned());
        let updated = record.clone();
        drop(guard);
        self.emit(HANDOFF_CHANGED_EVENT, json!(updated));
        self.emit(STATE_CHANGED_EVENT, json!({}));
        Ok(updated)
    }

    fn ensure_backend(
        &self,
        host: &RemoteDesktopHost,
        caller: &RdAgentCaller,
    ) -> Result<Arc<dyn AgentServerBackend>, RdError> {
        self.prune_idle_session();
        {
            let mut warm = self.warm.lock();
            if let Some(existing) = warm.as_mut() {
                if existing.backend.is_session_alive() {
                    existing.last_used = Instant::now();
                    return Ok(Arc::clone(&existing.backend));
                }
            }
        }

        // Serialize cold-connects so concurrent requests never spawn duplicate loopback sessions.
        let _connect_guard = self.connect_lock.lock();
        {
            let mut warm = self.warm.lock();
            if let Some(existing) = warm.as_mut() {
                if existing.backend.is_session_alive() {
                    existing.last_used = Instant::now();
                    return Ok(Arc::clone(&existing.backend));
                }
                if let Some(managed) = existing.managed.take() {
                    managed.shutdown();
                }
                *warm = None;
            }
        }

        let kick_gen = self.kick_generation.load(Ordering::SeqCst);
        let (enabled, allow_agent, _, _) = host.agent_policy();
        if !enabled {
            return Err(RdError::new(
                "RD_HOST_DISABLED",
                "Remote desktop hosting is off on this machine. Enable it in Settings > Remote Desktop.",
            ));
        }
        if !allow_agent {
            return Err(RdError::new(
                "RD_AGENT_DISABLED",
                "Agent control of remote desktop is disabled on this machine. Enable Settings > Remote Desktop > Allow agent control.",
            ));
        }

        #[cfg(any(test, feature = "test-support"))]
        if let Some(backend) = self.test_backend.lock().clone() {
            let mut warm = self.warm.lock();
            *warm = Some(WarmSession {
                managed: None,
                backend: Arc::clone(&backend),
                last_used: Instant::now(),
            });
            return Ok(backend);
        }

        let label = format!("Ferryx Agent ({})", caller.controller_label);
        let (grant, tcp_port, udp_port) = host.pair_local(&label)?;
        let key = base64::engine::general_purpose::STANDARD
            .decode(grant.key_b64.trim())
            .map_err(|e| RdError::new("INTERNAL_ERROR", format!("invalid local RD key: {e}")))?;
        let pairing = PairingRecord {
            id: grant.pairing_id,
            name: grant.host_name,
            key,
            added_at_unix_ms: now_unix_ms(),
            last_endpoint: None,
            endpoint_aliases: Vec::new(),
            relay_url: None,
            relay_host_id: None,
            trust: ferryx_rd_proto::PairingTrust::Owner,
        };
        let managed = Arc::new(
            ManagedRdAgentSession::connect_with_pairing(
                "127.0.0.1",
                tcp_port,
                udp_port,
                label,
                pairing,
            )
            .map_err(|err| RdError::new(crate::classify_host_error_code(&err), err))?,
        );
        // Re-check policy & kick generation after the blocking connect so a revocation or
        // Stop Agent that raced with connect_with_pairing never installs a live session.
        let (still_enabled, still_allow_agent, _, _) = host.agent_policy();
        if !still_enabled
            || !still_allow_agent
            || self.kick_generation.load(Ordering::SeqCst) != kick_gen
        {
            managed.shutdown();
            return Err(if !still_enabled {
                RdError::new(
                    "RD_HOST_DISABLED",
                    "Remote desktop hosting was disabled while connecting.",
                )
            } else if !still_allow_agent {
                RdError::new(
                    "RD_AGENT_DISABLED",
                    "Agent control was disabled while connecting.",
                )
            } else {
                RdError::new(
                    "RD_SESSION_DISCONNECTED",
                    "Agent control session was stopped while connecting.",
                )
            });
        }
        let backend = managed.backend();
        let mut warm = self.warm.lock();
        *warm = Some(WarmSession {
            managed: Some(managed),
            backend: Arc::clone(&backend),
            last_used: Instant::now(),
        });
        Ok(backend)
    }

    fn ensure_not_owned_by_other(&self, caller: &RdAgentCaller) -> Result<(), RdError> {
        let now = Instant::now();
        let guard = self.lease.lock();
        if let Some(active) = guard.as_ref() {
            if now < active.expires_at && active.controller_id != caller.controller_id {
                return Err(RdError::new(
                    "RD_DRIVER_BUSY",
                    format!(
                        "another controller ({}) currently holds the remote desktop driver lease",
                        active.label
                    ),
                ));
            }
        }
        Ok(())
    }

    fn verify_and_renew_lease(
        &self,
        caller: &RdAgentCaller,
        lease_token: Option<&str>,
    ) -> Result<RdAgentLeaseSummary, RdError> {
        let now = Instant::now();
        let now_ms = now_unix_ms();
        let mut guard = self.lease.lock();
        let Some(active) = guard.as_mut() else {
            return Err(RdError::new(
                "RD_DRIVER_REQUIRED",
                "claim the remote desktop driver lease (`rd driver claim`) before sending input",
            ));
        };
        if now >= active.expires_at {
            *guard = None;
            drop(guard);
            self.emit(STATE_CHANGED_EVENT, json!({}));
            return Err(RdError::new(
                "RD_DRIVER_EXPIRED",
                "your remote desktop driver lease expired; claim a new lease before continuing",
            ));
        }
        let token_matches = lease_token.is_some_and(|t| t == active.token);
        if active.controller_id != caller.controller_id || !token_matches {
            return Err(RdError::new(
                "RD_DRIVER_BUSY",
                format!(
                    "another controller ({}) currently holds the remote desktop driver lease",
                    active.label
                ),
            ));
        }
        active.expires_at = now + active.ttl;
        active.expires_at_ms = now_ms.saturating_add(active.ttl.as_millis() as u64);
        Ok(active.summary())
    }

    fn check_not_in_handoff(&self) -> Result<(), RdError> {
        let guard = self.handoff.lock();
        if let Some(record) = guard.as_ref() {
            if record.status == RdHandoffStatus::Pending {
                return Err(RdError::new(
                    "RD_HANDOFF_ACTIVE",
                    format!(
                        "remote desktop is handed off to the user (request {}): {}",
                        record.request_id,
                        record.reason.as_deref().unwrap_or("waiting for user")
                    ),
                ));
            }
        }
        Ok(())
    }

    pub async fn execute(
        self: &Arc<Self>,
        host: &Arc<RemoteDesktopHost>,
        caller: RdAgentCaller,
        op: RdAgentOp,
    ) -> Result<Value, RdError> {
        self.ensure_watchdog();
        if self.prune_expired_lease() {
            self.release_tracked_inputs_if_connected().await;
        }
        let op_name = op.name();
        let result = self.execute_inner(host, &caller, op).await;
        match &result {
            Ok(_) => self.record_audit(&caller, op_name, "ok"),
            Err(err) => self.record_audit(&caller, op_name, err.code),
        }
        result
    }

    async fn execute_inner(
        self: &Arc<Self>,
        host: &Arc<RemoteDesktopHost>,
        caller: &RdAgentCaller,
        op: RdAgentOp,
    ) -> Result<Value, RdError> {
        let (enabled, allow_agent, allow_input, allow_clipboard) = host.agent_policy();

        // Status & HandoffStatus are always observable even when disabled so agents can report
        // actionable guidance without guessing.
        if matches!(op, RdAgentOp::Status) {
            return Ok(json!({
                "ok": true,
                "enabled": enabled,
                "allowAgentControl": allow_agent,
                "allowInput": allow_input,
                "allowClipboard": allow_clipboard,
                "hostOs": std::env::consts::OS,
                "lease": self.active_lease_summary(),
                "handoff": self.current_handoff(),
            }));
        }
        if matches!(op, RdAgentOp::HandoffStatus) {
            let record = self.current_handoff().unwrap_or(RdHandoffRecord {
                request_id: String::new(),
                status: RdHandoffStatus::Idle,
                reason: None,
                controller_id: None,
                requested_at_ms: 0,
                updated_at_ms: 0,
                resolved_by: None,
            });
            return Ok(json!({ "ok": true, "handoff": record }));
        }
        if matches!(op, RdAgentOp::Disconnect) {
            self.ensure_not_owned_by_other(caller)?;
            self.release_tracked_inputs_if_connected().await;
            let mut drop_lease = false;
            {
                let mut guard = self.lease.lock();
                if guard
                    .as_ref()
                    .is_some_and(|l| l.controller_id == caller.controller_id)
                {
                    *guard = None;
                    drop_lease = true;
                }
            }
            self.teardown_warm_session_async().await;
            if drop_lease {
                self.emit(STATE_CHANGED_EVENT, json!({}));
            }
            return Ok(json!({ "ok": true, "disconnected": true }));
        }

        if !enabled {
            return Err(RdError::new(
                "RD_HOST_DISABLED",
                "Remote desktop hosting is off on this machine. Enable it in Settings > Remote Desktop.",
            ));
        }
        if !allow_agent {
            return Err(RdError::new(
                "RD_AGENT_DISABLED",
                "Agent control of remote desktop is disabled on this machine. Enable Settings > Remote Desktop > Allow agent control.",
            ));
        }

        match op {
            RdAgentOp::DoneHandoff { outcome } => {
                // Agents cannot resolve their own handoff lock or resolve over the remote agent
                // route; owners resolve via Desktop UI, `/handoff/resolve`, or local CLI outside
                // an agent session.
                let self_requested = self.handoff.lock().as_ref().is_some_and(|record| {
                    record.status == RdHandoffStatus::Pending
                        && record.controller_id.as_deref() == Some(caller.controller_id.as_str())
                });
                if caller.source_machine_id.is_some() || self_requested {
                    return Err(RdError::new(
                        "RD_HANDOFF_ACTIVE",
                        "only the desktop owner may resolve a pending handoff (resolve in Ferryx Desktop UI or local `ferryx-cli rd handoff done`)",
                    ));
                }
                let record =
                    self.resolve_handoff(None, outcome.as_deref(), &caller.controller_label)?;
                Ok(json!({ "ok": true, "handoff": record }))
            }
            RdAgentOp::DriverClaim { ttl_secs } => {
                let ttl = Duration::from_secs(
                    ttl_secs
                        .unwrap_or(DEFAULT_LEASE_TTL_SECS)
                        .clamp(5, MAX_LEASE_TTL_SECS),
                );
                let now = Instant::now();
                let now_ms = now_unix_ms();
                let mut guard = self.lease.lock();
                if let Some(existing) = guard.as_ref() {
                    if now < existing.expires_at && existing.controller_id != caller.controller_id {
                        return Err(RdError::new(
                            "RD_DRIVER_BUSY",
                            format!(
                                "another controller ({}) currently holds the remote desktop driver lease",
                                existing.label
                            ),
                        ));
                    }
                }
                let token = uuid::Uuid::new_v4().to_string();
                let active = ActiveLease {
                    controller_id: caller.controller_id.clone(),
                    label: caller.controller_label.clone(),
                    source_machine_id: caller.source_machine_id.clone(),
                    token: token.clone(),
                    claimed_at_ms: now_ms,
                    ttl,
                    expires_at: now + ttl,
                    expires_at_ms: now_ms.saturating_add(ttl.as_millis() as u64),
                };
                let summary = active.summary();
                *guard = Some(active);
                drop(guard);
                self.emit(STATE_CHANGED_EVENT, json!({}));
                Ok(json!({
                    "ok": true,
                    "leaseToken": token,
                    "lease": summary,
                }))
            }
            RdAgentOp::DriverHeartbeat { lease_token } => {
                let summary = self.verify_and_renew_lease(caller, Some(&lease_token))?;
                Ok(json!({ "ok": true, "lease": summary }))
            }
            RdAgentOp::DriverRelease { lease_token } => {
                let _ = self.verify_and_renew_lease(caller, Some(&lease_token))?;
                self.release_tracked_inputs_if_connected().await;
                *self.lease.lock() = None;
                self.emit(STATE_CHANGED_EVENT, json!({}));
                Ok(json!({ "ok": true, "released": true }))
            }
            RdAgentOp::RequestHelp {
                reason,
                lease_token,
            } => {
                let trimmed = reason.trim();
                if trimmed.is_empty() || trimmed.len() > MAX_HANDOFF_REASON_BYTES {
                    return Err(RdError::new(
                        "INVALID_REQUEST",
                        "handoff reason must be 1..=512 bytes",
                    ));
                }
                if let Some(token) = lease_token.as_deref() {
                    let _ = self.verify_and_renew_lease(caller, Some(token))?;
                } else {
                    self.ensure_not_owned_by_other(caller)?;
                }
                self.release_tracked_inputs_if_connected().await;
                let now_ms = now_unix_ms();
                let record = RdHandoffRecord {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    status: RdHandoffStatus::Pending,
                    reason: Some(trimmed.to_owned()),
                    controller_id: Some(caller.controller_id.clone()),
                    requested_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    resolved_by: None,
                };
                *self.handoff.lock() = Some(record.clone());
                self.emit(HANDOFF_CHANGED_EVENT, json!(record));
                self.emit(STATE_CHANGED_EVENT, json!({}));
                Ok(json!({ "ok": true, "handoff": record }))
            }
            RdAgentOp::ScreenInfo => {
                let this = Arc::clone(self);
                let host = Arc::clone(host);
                let caller = caller.clone();
                let info = ferryx_foundation::task::spawn_blocking(move || {
                    let backend = this.ensure_backend(&host, &caller)?;
                    Ok::<_, RdError>(backend.get_extended_screen_info())
                })
                .await
                .map_err(|e| RdError::new("INTERNAL_ERROR", e.to_string()))??;
                Ok(json!({
                    "ok": true,
                    "screen": info,
                    "hostOs": info.host_os.as_deref().unwrap_or(std::env::consts::OS),
                }))
            }
            RdAgentOp::Screenshot {
                format,
                quality,
                max_edge,
                crop,
                include_cursor,
            } => {
                let this = Arc::clone(self);
                let host = Arc::clone(host);
                let caller = caller.clone();
                let options = ScreenshotOptions {
                    format: convert_format(format),
                    quality,
                    max_edge: match max_edge {
                        Some(0) => None,
                        Some(edge) => Some(edge),
                        None => Some(DEFAULT_SCREENSHOT_MAX_EDGE),
                    },
                    crop: crop.map(convert_crop),
                    include_cursor,
                };
                ferryx_foundation::task::spawn_blocking(move || {
                    let backend = this.ensure_backend(&host, &caller)?;
                    if !backend.is_session_alive() {
                        return Err(RdError::new(
                            "RD_SESSION_DISCONNECTED",
                            "remote desktop session disconnected",
                        ));
                    }
                    let Some(snapshot) = backend.get_latest_frame_snapshot() else {
                        return Err(RdError::new(
                            "RD_NO_FRAME",
                            "no decoded video frame available yet; retry briefly",
                        ));
                    };
                    let cursor_overlay = options
                        .include_cursor
                        .then(|| backend.get_cursor_overlay())
                        .flatten();
                    let screen = backend.get_extended_screen_info();
                    let encoded = encode_nv12_screenshot_with_options(
                        snapshot.width,
                        snapshot.height,
                        &snapshot.buffer,
                        options,
                        cursor_overlay.as_ref(),
                    )
                    .map_err(|err| {
                        let code = if err.starts_with("RD_SCREENSHOT_TOO_LARGE") {
                            "RD_SCREENSHOT_TOO_LARGE"
                        } else {
                            "RD_SCREENSHOT_FAILED"
                        };
                        RdError::new(code, err)
                    })?;
                    let mut out = json!({
                        "ok": true,
                        "format": encoded.format,
                        "mimeType": encoded.mime_type,
                        "width": encoded.width,
                        "height": encoded.height,
                        "sourceWidth": encoded.source_width,
                        "sourceHeight": encoded.source_height,
                        "logicalWidth": screen.screen.logical_width,
                        "logicalHeight": screen.screen.logical_height,
                        "scale": screen.screen.scale,
                        "activeDisplay": screen.active_display,
                        "hostOs": screen.host_os.as_deref().unwrap_or(std::env::consts::OS),
                        "bytes": encoded.bytes,
                        "base64": encoded.base64,
                    });
                    if let Some(applied) = encoded.crop_applied {
                        out["crop"] = json!(applied);
                    }
                    if let Some(cursor) = screen.cursor {
                        out["cursor"] = json!(cursor);
                    }
                    if let Some(meta) = snapshot.metadata {
                        out["frameId"] = json!(meta.frame_id);
                        out["timestampMs"] = json!(meta.timestamp_ms);
                        out["ageMs"] = json!(meta.age_ms);
                    }
                    Ok(out)
                })
                .await
                .map_err(|e| RdError::new("INTERNAL_ERROR", e.to_string()))?
            }
            RdAgentOp::WaitScreenChange {
                last_frame_id,
                timeout_ms,
            } => {
                let this = Arc::clone(self);
                let host = Arc::clone(host);
                let caller = caller.clone();
                let backend = ferryx_foundation::task::spawn_blocking(move || {
                    this.ensure_backend(&host, &caller)
                })
                .await
                .map_err(|e| RdError::new("INTERNAL_ERROR", e.to_string()))??;

                let timeout = Duration::from_millis(timeout_ms.unwrap_or(5000).min(30000));
                let start = Instant::now();
                let notify = backend.frame_changed_notify();
                loop {
                    if !backend.is_session_alive() {
                        return Err(RdError::new(
                            "RD_SESSION_DISCONNECTED",
                            "remote desktop session disconnected",
                        ));
                    }
                    if let Some(ref notify) = notify {
                        let notified = notify.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if let Some(meta) = backend.get_latest_frame_metadata() {
                            if last_frame_id.is_none_or(|prev| meta.frame_id != prev) {
                                return Ok(json!({
                                    "ok": true,
                                    "changed": true,
                                    "frameId": meta.frame_id,
                                    "timestampMs": meta.timestamp_ms,
                                    "ageMs": meta.age_ms,
                                }));
                            }
                        }
                        let elapsed = start.elapsed();
                        if elapsed >= timeout {
                            return Ok(json!({
                                "ok": true,
                                "changed": false,
                                "timeout": true,
                                "frameId": last_frame_id.unwrap_or(0),
                            }));
                        }
                        let remaining = timeout.saturating_sub(elapsed);
                        let _ = tokio::time::timeout(
                            remaining.min(Duration::from_millis(250)),
                            notified,
                        )
                        .await;
                    } else {
                        if let Some(meta) = backend.get_latest_frame_metadata() {
                            if last_frame_id.is_none_or(|prev| meta.frame_id != prev) {
                                return Ok(json!({
                                    "ok": true,
                                    "changed": true,
                                    "frameId": meta.frame_id,
                                    "timestampMs": meta.timestamp_ms,
                                    "ageMs": meta.age_ms,
                                }));
                            }
                        }
                        let elapsed = start.elapsed();
                        if elapsed >= timeout {
                            return Ok(json!({
                                "ok": true,
                                "changed": false,
                                "timeout": true,
                                "frameId": last_frame_id.unwrap_or(0),
                            }));
                        }
                        let remaining = timeout.saturating_sub(elapsed);
                        tokio::time::sleep(Duration::from_millis(25).min(remaining)).await;
                    }
                }
            }
            RdAgentOp::SwitchDisplay {
                display_index,
                lease_token,
            } => {
                self.check_not_in_handoff()?;
                if !allow_input {
                    return Err(RdError::new(
                        "RD_INPUT_DISABLED",
                        "Remote desktop display/input control is disabled on this machine. Enable Settings > Remote Desktop > Allow input.",
                    ));
                }
                let _ = self.verify_and_renew_lease(caller, lease_token.as_deref())?;
                let this = Arc::clone(self);
                let host = Arc::clone(host);
                let caller = caller.clone();
                let screen = ferryx_foundation::task::spawn_blocking(move || {
                    let backend = this.ensure_backend(&host, &caller)?;
                    backend
                        .switch_display(display_index)
                        .map_err(|err| RdError::new("RD_DISPLAY_SWITCH_FAILED", err))
                })
                .await
                .map_err(|e| RdError::new("INTERNAL_ERROR", e.to_string()))??;
                Ok(json!({ "ok": true, "screen": screen }))
            }
            RdAgentOp::ClipboardRead => {
                if !allow_clipboard {
                    return Err(RdError::new(
                        "RD_CLIPBOARD_DISABLED",
                        "Remote desktop clipboard sharing is disabled on this machine.",
                    ));
                }
                let this = Arc::clone(self);
                let host = Arc::clone(host);
                let caller = caller.clone();
                let text = ferryx_foundation::task::spawn_blocking(move || {
                    let backend = this.ensure_backend(&host, &caller)?;
                    backend
                        .read_clipboard()
                        .map_err(|err| RdError::new("RD_CLIPBOARD_FAILED", err))
                })
                .await
                .map_err(|e| RdError::new("INTERNAL_ERROR", e.to_string()))??;
                Ok(json!({ "ok": true, "text": text }))
            }
            RdAgentOp::ClipboardWrite { text, lease_token } => {
                self.check_not_in_handoff()?;
                if !allow_clipboard {
                    return Err(RdError::new(
                        "RD_CLIPBOARD_DISABLED",
                        "Remote desktop clipboard sharing is disabled on this machine.",
                    ));
                }
                let _ = self.verify_and_renew_lease(caller, lease_token.as_deref())?;
                let bytes = text.len();
                let this = Arc::clone(self);
                let host = Arc::clone(host);
                let caller = caller.clone();
                ferryx_foundation::task::spawn_blocking(move || {
                    let backend = this.ensure_backend(&host, &caller)?;
                    backend
                        .write_clipboard(&text)
                        .map_err(|err| RdError::new("RD_CLIPBOARD_FAILED", err))
                })
                .await
                .map_err(|e| RdError::new("INTERNAL_ERROR", e.to_string()))??;
                Ok(json!({ "ok": true, "bytes": bytes }))
            }
            RdAgentOp::ReleaseAll { lease_token } => {
                if let Some(token) = lease_token.as_deref() {
                    let _ = self.verify_and_renew_lease(caller, Some(token))?;
                } else {
                    self.ensure_not_owned_by_other(caller)?;
                }
                let this = Arc::clone(self);
                let host = Arc::clone(host);
                let caller = caller.clone();
                let backend = ferryx_foundation::task::spawn_blocking(move || {
                    this.ensure_backend(&host, &caller)
                })
                .await
                .map_err(|e| RdError::new("INTERNAL_ERROR", e.to_string()))??;
                let mut state = self.input_state.lock().await;
                let (tracker, pos) = &mut *state;
                let events = tracker.release_all(pos.0, pos.1);
                let (count, err) = ferryx_foundation::task::spawn_blocking(move || {
                    let mut sent = 0usize;
                    let mut first_err: Option<String> = None;
                    for event in events {
                        match backend.send_input_event(event) {
                            Ok(()) => sent += 1,
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(e);
                                }
                            }
                        }
                    }
                    (sent, first_err)
                })
                .await
                .map_err(|e| RdError::new("INTERNAL_ERROR", e.to_string()))?;
                if let Some(err) = err {
                    return Err(RdError::new("RD_INPUT_FAILED", err));
                }
                Ok(json!({ "ok": true, "eventsSent": count }))
            }
            RdAgentOp::Action {
                action,
                lease_token,
            } => {
                self.dispatch_actions(
                    host,
                    caller,
                    vec![action],
                    lease_token.as_deref(),
                    allow_input,
                    allow_clipboard,
                )
                .await
            }
            RdAgentOp::Batch {
                actions,
                lease_token,
            } => {
                self.dispatch_actions(
                    host,
                    caller,
                    actions,
                    lease_token.as_deref(),
                    allow_input,
                    allow_clipboard,
                )
                .await
            }
            RdAgentOp::Status | RdAgentOp::HandoffStatus | RdAgentOp::Disconnect => {
                unreachable!("handled above")
            }
        }
    }

    async fn dispatch_actions(
        self: &Arc<Self>,
        host: &Arc<RemoteDesktopHost>,
        caller: &RdAgentCaller,
        actions: Vec<RdAgentInputAction>,
        lease_token: Option<&str>,
        allow_input: bool,
        allow_clipboard: bool,
    ) -> Result<Value, RdError> {
        self.check_not_in_handoff()?;
        if !allow_input {
            return Err(RdError::new(
                "RD_INPUT_DISABLED",
                "Remote desktop mouse/keyboard input is disabled on this machine. Enable Settings > Remote Desktop > Allow input.",
            ));
        }
        if !allow_clipboard
            && actions.iter().any(|action| {
                matches!(
                    action,
                    RdAgentInputAction::TypeText {
                        paste_mode: true,
                        ..
                    }
                )
            })
        {
            return Err(RdError::new(
                "RD_CLIPBOARD_DISABLED",
                "Remote desktop clipboard sharing is disabled on this machine; paste mode requires Allow clipboard.",
            ));
        }
        let lease = self.verify_and_renew_lease(caller, lease_token)?;
        let this = Arc::clone(self);
        let host = Arc::clone(host);
        let caller = caller.clone();
        let backend =
            ferryx_foundation::task::spawn_blocking(move || this.ensure_backend(&host, &caller))
                .await
                .map_err(|e| RdError::new("INTERNAL_ERROR", e.to_string()))??;
        if !backend.is_session_alive() {
            return Err(RdError::new(
                "RD_SESSION_DISCONNECTED",
                "remote desktop session disconnected",
            ));
        }
        let converted: Vec<AgentAction> = actions.into_iter().map(convert_action).collect();
        let mut state = self.input_state.lock().await;
        let (tracker, pos) = &mut *state;
        match execute_agent_actions_async(&backend, &converted, tracker, pos, true).await {
            Ok(events_sent) => Ok(json!({
                "ok": true,
                "eventsSent": events_sent,
                "lease": lease,
            })),
            Err(ActionDispatchError::Invalid(err)) => Err(input_error("INVALID_REQUEST", err)),
            Err(ActionDispatchError::Backend(err)) => Err(input_error("RD_INPUT_FAILED", err)),
        }
    }
}
