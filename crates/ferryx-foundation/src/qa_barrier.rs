//! Pure private QA barrier channel core behind the `local-split-qa` Cargo feature.
//!
//! Contains the Tauri-free barrier protocol, arm/held/release/receipt file I/O,
//! off-runtime helpers, fixture inventory/creation DTOs, write-ack hold, and
//! daemon listener-stall gate. Tauri commands, daemon client observation, and
//! GUI boot orchestration remain in `ferryx::ipc::qa_barrier`.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{json, Value};

use crate::blocking::run_blocking;
use crate::debug::{PaneLivenessSnapshot, PaneLivenessVerdict};
use crate::ipc_error::{IpcError, IpcErrorCode};

pub const PRODUCER_ID: &str = "ipc-qa-barrier";
pub const WRITE_BARRIER: &str = "backend-write";
pub const PRESENTATION_BARRIER: &str = "presentation";
/// Daemon-wide listener stall (todo 12 Q04): data connections are accepted but their handshake
/// is not answered until the runner releases this barrier.
pub const LISTENER_STALL_BARRIER: &str = "daemon-listener-stall";

static NATIVE_EVENT_WRITE: Mutex<()> = Mutex::new(());

/// Runner contract: the operation nonce is handed to the product through the
/// private inherited env as well as through every arm file. Scenarios that
/// pre-arm no barrier (split-cancel, suspension-ownership, stale-binding) have
/// no arm to read it from, yet every emission must echo it or
/// `correlateReceipt` rejects the line.
pub const OPERATION_ID_ENV: &str = "FERRYX_QA_OPERATION_ID";
/// Runner contract: the fixture kinds the GUI lane must CONSTRUCT before it
/// settles `fixture-setup`, as a comma-separated list handed over in the same
/// private env as the channel itself. Absent or empty constructs nothing, so a
/// normal launch - and a runner that predates the key - reaches no creation path
/// at all.
pub const FIXTURE_KINDS_ENV: &str = "FERRYX_QA_FIXTURE_KINDS";


/// One fixture kind the runner can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QaFixtureKind {
    /// A session that exists and is running.
    Source,
    /// A session this QA boot really created through the local-split create path.
    Created,
    /// A session the daemon reports running and unblocked.
    Idle,
    /// A genuinely stopped, unowned session.
    ExternallyStopped,
    /// A session adopted through a real retained handover.
    Adopted,
    /// Not a session: the daemon accepts data connections but does not answer their handshake
    /// until the runner releases `daemon-listener-stall` (todo 12, Q04). Armed at runtime through
    /// `<barrier>/daemon-listener-stall.arm.json`; see [`daemon_listener_stall_gate`].
    DaemonListenerStall,
}

impl QaFixtureKind {
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim() {
            "source" => Some(Self::Source),
            "created" => Some(Self::Created),
            "idle" => Some(Self::Idle),
            "externally-stopped" => Some(Self::ExternallyStopped),
            "adopted" => Some(Self::Adopted),
            LISTENER_STALL_BARRIER => Some(Self::DaemonListenerStall),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Created => "created",
            Self::Idle => "idle",
            Self::ExternallyStopped => "externally-stopped",
            Self::Adopted => "adopted",
            Self::DaemonListenerStall => LISTENER_STALL_BARRIER,
        }
    }

    /// The real construction path this lane can drive for the kind, or the exact
    /// hook the kind needs instead of a session this lane cannot honestly build.
    pub fn creation(self) -> FixtureCreation {
        match self {
            Self::Source | Self::Idle => FixtureCreation::PlainSpawn,
            Self::Created => FixtureCreation::LocalSplit,
            // A stopped-but-unowned session is a plain spawn whose process is then
            // really stopped through the PTY signal path. Measured: that path sends
            // a raw `SIGSTOP` (`terminal/session.rs` `TerminalSignal::Stop =>
            // libc::SIGSTOP`) and never touches `suspension.rs::ownership()`, so the
            // suspension ledger holds no entry and `classify_stop_source` reports
            // `External` - the honest classification for a stop it did not actuate.
            Self::ExternallyStopped => FixtureCreation::StoppedPlainSpawn,
            // An adopted session needs a real retained handover: the
            // predecessor-export/successor-adopt producers over daemon/handover.rs.
            Self::Adopted => FixtureCreation::Unsupported(
                "needs a real retained handover (predecessor-export/successor-adopt producers in daemon/qa_producers.rs over daemon/handover.rs); out of scope for fixture construction",
            ),
            // A daemon-wide fixture, not a session: the runner arms it through the barrier dir
            // while the daemon runs, and every handshake waits in daemon_listener_stall_gate.
            Self::DaemonListenerStall => FixtureCreation::Unsupported(
                "daemon-wide fixture, not a session: arm <barrier>/daemon-listener-stall.arm.json and release it with daemon-listener-stall.release.json",
            ),
        }
    }
}

/// How this lane can really construct one fixture kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureCreation {
    /// The daemon's plain spawn (`DaemonRequest::Spawn`), the request the GUI
    /// issues when it opens a terminal.
    PlainSpawn,
    /// The local-split create path (`prepare_local_split_until` ->
    /// `create_local_split_until`), the path the GUI's create-only branch uses.
    LocalSplit,
    /// The daemon's plain spawn, followed by an external stop of the fixture's
    /// process through the PTY signal path (`TerminalSignal::Stop` -> `SIGSTOP`).
    /// That path deliberately does NOT go through the suspension ownership ledger
    /// (`terminal/suspension.rs::ownership()`), so the resulting stop is exactly
    /// what this kind means: a real, kernel-observed stop that the suspension
    /// subsystem never actuated and must therefore never claim or auto-resume.
    StoppedPlainSpawn,
    /// Not constructible from this lane: the exact hook the kind needs.
    Unsupported(&'static str),
}

/// Parses the runner's comma-separated fixture-kind list.
///
/// An unknown name is refused rather than dropped: a runner typo must fail loudly
/// instead of producing a half-built fixture that then reads as a product defect.
/// Duplicates collapse, because one session per kind is what the runner's fixture
/// validator asks for.
pub fn parse_fixture_kinds(raw: Option<&str>) -> Result<Vec<QaFixtureKind>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let mut kinds = Vec::new();
    for name in raw.split(',') {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let kind =
            QaFixtureKind::parse(name).ok_or_else(|| format!("unknown fixture kind '{name}'"))?;
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    Ok(kinds)
}


/// Release-watch cadence of the feature-gated watcher task. Never a hot path:
/// the channel only exists when the runner installed a private barrier dir.
pub const RELEASE_POLL_MS: u64 = 25;
/// The classifier treats a write pending for >250ms as `BlockedInIpcWrite`.
/// The held receipt is only written once the real pending age passed that
/// threshold, so the verdict is measured evidence, not an artifact of
/// measurement timing.
pub const WRITE_PENDING_THRESHOLD_GRACE_MS: u64 = 300;
const DEFAULT_DEADLINE_MS: u64 = 15_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseOutcome {
    Released,
    DeadlineExceeded,
}

impl ReleaseOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            ReleaseOutcome::Released => "released",
            ReleaseOutcome::DeadlineExceeded => "deadline-exceeded",
        }
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ArmSpec {
    pub name: String,
    #[serde(rename = "runId")]
    pub run_id: String,
    #[serde(rename = "operationId")]
    pub operation_id: String,
    #[serde(rename = "deadlineMs", default = "default_deadline_ms")]
    pub deadline_ms: u64,
    #[serde(rename = "targetRole", default)]
    pub target_role: Option<String>,
    #[serde(rename = "targetBackendSessionId", default)]
    pub target_backend_session_id: Option<String>,
    #[serde(rename = "clientRequestId", default)]
    pub client_request_id: Option<String>,
    #[serde(rename = "sourceBackendSessionId", default)]
    pub source_backend_session_id: Option<String>,
    #[serde(rename = "workspaceId", default)]
    pub workspace_id: Option<String>,
    #[serde(rename = "worktreePath", default)]
    pub worktree_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QaReservationSelector {
    pub run_id: String,
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_backend_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_role: Option<String>,
}

impl QaReservationSelector {
    pub fn validate_target_role(&self) -> Result<(), &'static str> {
        if let Some(ref role) = self.target_role {
            if role == "predecessor" || role == "successor" {
                Ok(())
            } else {
                Err("targetRole must be 'predecessor' or 'successor', never a session ID or wildcard")
            }
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QaBoundAck {
    pub name: String,
    pub run_id: String,
    pub operation_id: String,
    pub producer: String,
    pub producer_pid: u32,
    pub target_backend_session_id: String,
    pub bound_at_ms: u64,
}

fn default_deadline_ms() -> u64 {
    DEFAULT_DEADLINE_MS
}

#[derive(Debug, Clone)]
pub struct QaBarrierHeldEvent {
    pub name: String,
    pub session_id: String,
    pub stage: String,
    pub payload: Value,
}

#[derive(Debug, Clone)]
pub struct QaBarrierReceiptEvent {
    pub name: String,
    pub line_index: usize,
    pub payload: Value,
}

pub struct QaBarrierChannel {
    dir: PathBuf,
    run_id: String,
    pid: u32,
    arms: Mutex<HashMap<String, ArmSpec>>,
    /// The runner's operation nonce as handed over through the private env.
    /// Authoritative when present: a scenario that arms no barrier still needs
    /// a correlation identity for every receipt it settles.
    operation_nonce: Option<String>,
    /// Line counters per receipt file so appends stay one-JSON-per-line.
    receipt_lines: Mutex<HashMap<String, usize>>,
    held_tx: tokio::sync::broadcast::Sender<QaBarrierHeldEvent>,
    receipt_tx: tokio::sync::broadcast::Sender<QaBarrierReceiptEvent>,
}

static ACTIVE: RwLock<Option<Arc<QaBarrierChannel>>> = RwLock::new(None);

/// The producer-side channel, present only when the QA harness installed it
/// from the runner env. Default/release builds never reach any caller of this.
pub fn active_channel() -> Option<Arc<QaBarrierChannel>> {
    ACTIVE.read().ok().and_then(|guard| guard.clone())
}

pub fn install(channel: QaBarrierChannel) {
    if let Ok(mut guard) = ACTIVE.write() {
        *guard = Some(Arc::new(channel));
    }
}

pub fn deactivate() {
    if let Ok(mut guard) = ACTIVE.write() {
        *guard = None;
    }
}


/// Async hook installed by the desktop/daemon crate so `ferryx-native-terminal-host`
/// can observe daemon liveness facts without `ferryx-foundation` depending on `ferryx-daemon-client`.
pub type QaDaemonLivenessObserver = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = QaDaemonLiveness> + Send>> + Send + Sync,
>;

static QA_DAEMON_LIVENESS_OBSERVER: RwLock<Option<QaDaemonLivenessObserver>> = RwLock::new(None);

pub fn install_daemon_liveness_observer(observer: QaDaemonLivenessObserver) {
    if let Ok(mut guard) = QA_DAEMON_LIVENESS_OBSERVER.write() {
        *guard = Some(observer);
    }
}

pub fn clear_daemon_liveness_observer() {
    if let Ok(mut guard) = QA_DAEMON_LIVENESS_OBSERVER.write() {
        *guard = None;
    }
}

pub async fn observe_installed_daemon_liveness(session_id: &str) -> Option<QaDaemonLiveness> {
    let observer = QA_DAEMON_LIVENESS_OBSERVER
        .read()
        .ok()
        .and_then(|guard| guard.clone())?;
    Some(observer(session_id.to_string()).await)
}

/// The daemon's own liveness facts for one session, as THIS process observed
/// them. Every field stays `None` unless the daemon really reported it: the
/// classifier reads `false` as "verified not blocked", so an unobserved fact must
/// never be defaulted to `false`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QaDaemonLiveness {
    /// True only when the daemon answered a real describe for the session.
    pub observed: bool,
    pub reader_paused: Option<bool>,
    pub kernel_stopped: Option<bool>,
    pub suspended: Option<bool>,
    pub daemon_epoch: Option<String>,
    /// Why the facts could not be observed, when they could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

impl QaDaemonLiveness {
    /// Applies the observed facts to a snapshot. Unobserved fields are left
    /// exactly as they were (`None`), so the classifier keeps answering `Unknown`
    /// with `evidenceMissing` instead of a fabricated recovery.
    pub fn apply(&self, snapshot: &mut PaneLivenessSnapshot) {
        if let Some(value) = self.reader_paused {
            snapshot.reader_paused = Some(value);
        }
        if let Some(value) = self.kernel_stopped {
            snapshot.kernel_stopped = Some(value);
        }
        if let Some(value) = self.suspended {
            snapshot.suspended = Some(value);
        }
        if let Some(ref epoch) = self.daemon_epoch {
            snapshot.daemon_epoch = Some(epoch.clone());
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn write_json_atomic(
    dir: &std::path::Path,
    file: &str,
    value: &Value,
) -> std::io::Result<()> {
    let tmp = dir.join(format!(".{file}.tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(value).unwrap_or_default())?;
    std::fs::rename(tmp, dir.join(file))
}

impl QaBarrierChannel {
    pub fn snapshot_listener_ready(&self, observation: &Value) -> Result<(), IpcError> {
        let _guard = NATIVE_EVENT_WRITE.lock().map_err(|_| {
            IpcError::new(
                IpcErrorCode::IoError,
                "Snapshot listener writer poisoned",
            )
        })?;
        if observation["qaSnapshotAction"] == "unready" {
            if self
                .correlated_control("native-snapshot", "listener-ready.json")
                .is_some_and(|current| current["listenerId"] == observation["listenerId"])
            {
                std::fs::remove_file(self.dir.join("native-snapshot.listener-ready.json"))
                    .map_err(|error| {
                        IpcError::new(
                            IpcErrorCode::IoError,
                            error.to_string(),
                        )
                    })?;
            }
            return Ok(());
        }
        write_json_atomic(
            &self.dir,
            "native-snapshot.listener-ready.json",
            &json!({
                "runId": self.run_id, "operationId": self.operation_id(), "producerPid": self.pid,
                "listenerId": observation["listenerId"],
            }),
        )
        .map_err(|error| {
            IpcError::new(IpcErrorCode::IoError, error.to_string())
        })
    }

    pub fn snapshot_response_path(&self, request: &Value) -> Option<PathBuf> {
        let id = request.get("requestId")?.as_str()?;
        if uuid::Uuid::parse_str(id).ok()?.to_string() != id {
            return None;
        }
        Some(self.dir.join(format!("native-snapshot-{id}.response.json")))
    }

    pub fn write_requested_snapshot_response(
        &self,
        response: Value,
    ) -> Result<(), IpcError> {
        let error =
            |message: &str| IpcError::new(IpcErrorCode::IoError, message);
        let id = response
            .get("requestId")
            .and_then(Value::as_str)
            .ok_or_else(|| error("Snapshot request ID absent"))?;
        if uuid::Uuid::parse_str(id)
            .ok()
            .map(|value| value.to_string())
            .as_deref()
            != Some(id)
        {
            return Err(error("Invalid snapshot request ID"));
        }
        let request = self
            .correlated_control(&format!("native-snapshot-{id}"), "request.json")
            .ok_or_else(|| error("Snapshot request is absent or foreign"))?;
        let path = self
            .snapshot_response_path(&request)
            .ok_or_else(|| error("Invalid snapshot request ID"))?;
        if response["runId"] != request["runId"]
            || response["operationId"] != request["operationId"]
            || response["requestId"] != request["requestId"]
            || response["attachTuple"] != request["attachTuple"]
        {
            return Err(error("Snapshot response correlation mismatch"));
        }
        let _guard = NATIVE_EVENT_WRITE
            .lock()
            .map_err(|_| error("Snapshot response writer poisoned"))?;
        if path.exists() {
            return Err(error("Snapshot request already settled"));
        }
        if response["status"] == "ok" {
            self.validate_native_tuple(&request["attachTuple"])?;
            let snapshot = &response["snapshot"];
            if snapshot["attachTuple"] != request["attachTuple"]
                || snapshot["focus"]["paneIdentity"]
                    .as_str()
                    .is_none_or(str::is_empty)
                || snapshot["focus"]["inputPoint"]
                    .get("x")
                    .and_then(Value::as_f64)
                    .is_none()
                || snapshot["focus"]["inputPoint"]
                    .get("y")
                    .and_then(Value::as_f64)
                    .is_none()
                || snapshot["focus"]["inputPoint"] != snapshot["paneBounds"]["focusedInputPoint"]
                || snapshot["target"]["inputPoint"] != snapshot["paneBounds"]["inputPoint"]
                || snapshot["focus"]["focused"].as_bool()
                    != Some(
                        snapshot["focus"]["paneIdentity"] == request["attachTuple"]["paneIdentity"],
                    )
            {
                return Err(error(
                    "Snapshot lacks exact target or measured focus identity",
                ));
            }
            // Apply the same strict point/bounds gates without touching the
            // legacy last-writer file. Request responses are independent.
            self.validate_recovery_snapshot(snapshot)?;
        } else if response["status"] != "refused"
            || response["code"].as_str().is_none_or(str::is_empty)
        {
            return Err(error("Snapshot response requires success or typed refusal"));
        }
        let mut packet = response;
        packet["producerPid"] = json!(self.pid);
        packet["producer"] = json!(PRODUCER_ID);
        packet
            .as_object_mut()
            .ok_or_else(|| error("Invalid snapshot response"))?
            .remove("qaSnapshotAction");
        write_json_atomic(
            &self.dir,
            path.file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| error("Invalid snapshot path"))?,
            &packet,
        )
        .map_err(|cause| error(&cause.to_string()))
    }

    pub fn validate_native_tuple(&self, tuple: &Value) -> Result<String, IpcError> {
        let error = |message: String| IpcError::new(IpcErrorCode::IoError, message);
        let operation = self
            .operation_id()
            .ok_or_else(|| error("QA operation is absent".into()))?;
        let fields = [
            "backendSessionId",
            "incarnation",
            "daemonEpoch",
            "frontendSessionId",
            "paneIdentity",
            "bindingKey",
            "attemptGeneration",
        ];
        if fields
            .iter()
            .any(|field| tuple.get(field).is_none_or(Value::is_null))
            || fields[..6].iter().any(|field| {
                tuple
                    .get(field)
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            })
            || tuple
                .get("attemptGeneration")
                .and_then(Value::as_u64)
                .is_none()
        {
            return Err(error(
                "Native QA observation requires the complete seven-field attach tuple".into(),
            ));
        }
        if self.dir.file_name().and_then(|name| name.to_str()) != Some("barriers") {
            return Err(error(
                "Native QA observation requires the isolated barriers directory".into(),
            ));
        }
        Ok(operation)
    }

    fn native_receipts_dir(&self) -> Result<PathBuf, IpcError> {
        let parent = self
            .dir
            .parent()
            .ok_or_else(|| IpcError::new(IpcErrorCode::IoError, "QA profile is absent"))?;
        Ok(parent.join("receipts"))
    }

    pub fn validate_recovery_snapshot(&self, snapshot: &Value) -> Result<(), IpcError> {
        let error = |message: String| IpcError::new(IpcErrorCode::IoError, message);
        let tuple = snapshot
            .get("attachTuple")
            .ok_or_else(|| error("Native snapshot attach tuple is absent".into()))?;
        self.validate_native_tuple(tuple)?;
        let target = snapshot.get("target").and_then(|v| v.get("inputPoint"));
        let bounds = snapshot.get("paneBounds");
        let focus = snapshot.get("focus");
        let point = |value: Option<&Value>| {
            value.is_some_and(|p| {
                p.get("x").and_then(Value::as_f64).is_some()
                    && p.get("y").and_then(Value::as_f64).is_some()
            })
        };
        let bounds_valid = bounds.is_some_and(|b| {
            ["x", "y", "width", "height", "scaleFactor"]
                .iter()
                .all(|k| b.get(*k).and_then(Value::as_f64).is_some())
        });
        if !point(target)
            || !bounds_valid
            || !focus.is_some_and(|f| f.get("focused").and_then(Value::as_bool).is_some())
            || !point(bounds.and_then(|b| b.get("inputPoint")))
            || !point(bounds.and_then(|b| b.get("focusedInputPoint")))
        {
            return Err(error("Native snapshot requires measured target, active pane and focused pane input points, pane bounds and focus state".into()));
        }
        if focus
            .and_then(|f| f.get("focused"))
            .and_then(Value::as_bool)
            == Some(true)
            && !point(focus.and_then(|f| f.get("inputPoint")))
        {
            return Err(error(
                "Focused native pane requires its measured focus input point".into(),
            ));
        }
        snapshot
            .get("producerComponent")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| error("Native snapshot producer component is absent".into()))?;
        Ok(())
    }

    pub fn write_native_recovery_snapshot(&self, snapshot: Value) -> Result<(), IpcError> {
        self.validate_recovery_snapshot(&snapshot)?;
        let tuple = &snapshot["attachTuple"];
        let operation = self.validate_native_tuple(tuple)?;
        let focus = snapshot.get("focus");
        let component = &snapshot["producerComponent"];
        let error =
            |message: String| IpcError::new(IpcErrorCode::IoError, message);
        let payload = json!({ "runId": self.run_id, "operationId": operation,
            "producer": PRODUCER_ID, "producerPid": self.pid,
            "producerComponent": component, "kind": "current-binding",
            "attachTuple": tuple, "target": snapshot["target"], "focus": focus.unwrap(), "paneBounds": snapshot["paneBounds"] });
        let _guard = NATIVE_EVENT_WRITE
            .lock()
            .map_err(|_| error("Native receipt writer poisoned".into()))?;
        write_json_atomic(
            &self
                .native_receipts_dir()
                .map_err(|e| error(e.to_string()))?,
            "native-current.json",
            &payload,
        )
        .map_err(|cause| error(cause.to_string()))
    }

    pub fn append_native_recovery_event(&self, event: Value) -> Result<Value, IpcError> {
        use std::io::Write;
        let error = |message: String| IpcError::new(IpcErrorCode::IoError, message);
        let kind = event
            .get("kind")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| error("Native event kind is absent".into()))?;
        let tuple = event
            .get("attachTuple")
            .ok_or_else(|| error("Native event attach tuple is absent".into()))?;
        let operation = self.validate_native_tuple(tuple)?;
        let component = event
            .get("producerComponent")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| error("Native event producer component is absent".into()))?;
        let path = self
            .native_receipts_dir()
            .map_err(|e| error(e.to_string()))?
            .join("native-events.jsonl");
        let _guard = NATIVE_EVENT_WRITE
            .lock()
            .map_err(|_| error("Native receipt writer poisoned".into()))?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)
            .map_err(|cause| error(cause.to_string()))?;
        let mut existing = String::new();
        std::io::Read::read_to_string(&mut file, &mut existing)
            .map_err(|cause| error(cause.to_string()))?;
        let line_index = existing.lines().count();
        let mut payload = json!({ "runId": self.run_id, "operationId": operation,
            "producer": PRODUCER_ID, "producerPid": self.pid, "producerComponent": component,
            "kind": kind, "attachTuple": tuple, "payload": event.get("payload"),
            "lineIndex": line_index });
        if let Some(obj) = payload.as_object_mut() {
            for key in [
                "active",
                "outcome",
                "attempt",
                "bytes",
                "mutationId",
                "target",
            ] {
                if let Some(val) = event.get(key) {
                    obj.insert(key.to_string(), val.clone());
                }
            }
            if !obj.contains_key("target") {
                if let Some(session_id) = tuple.get("backendSessionId") {
                    obj.insert("target".to_string(), session_id.clone());
                }
            }
        }
        use std::io::Seek;
        file.seek(std::io::SeekFrom::End(0))
            .map_err(|cause| error(cause.to_string()))?;
        file.write_all(format!("{payload}\n").as_bytes())
            .map_err(|cause| error(cause.to_string()))?;
        file.sync_all().map_err(|cause| error(cause.to_string()))?;
        Ok(json!({ "path": path, "lineIndex": line_index, "event": payload }))
    }


    pub fn append_native_binding_persisted_value(&self, tuple: &Value) -> Result<(), IpcError> {
        use std::io::Write;
        let error = |message: String| IpcError::new(IpcErrorCode::IoError, message);
        let operation = self
            .operation_id()
            .ok_or_else(|| error("QA operation is absent".into()))?;
        self.validate_native_tuple(tuple)
            .map_err(|_| error("Native receipt requires the complete attach tuple".into()))?;
        if self.dir.file_name().and_then(|name| name.to_str()) != Some("barriers") {
            return Err(error(
                "Native receipt requires the isolated barriers directory".into(),
            ));
        }
        let parent = self
            .dir
            .parent()
            .ok_or_else(|| error("QA profile is absent".into()))?;
        let _guard = NATIVE_EVENT_WRITE
            .lock()
            .map_err(|_| error("Native receipt writer poisoned".into()))?;
        let payload = json!({ "runId": self.run_id, "operationId": operation,
            "producer": PRODUCER_ID, "producerPid": self.pid,
            "producerComponent": "native-persistence-completion", "kind": "binding-persisted",
            "attachTuple": tuple });
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(parent.join("receipts").join("native-events.jsonl"))
            .map_err(|cause| error(cause.to_string()))?;
        file.write_all(format!("{payload}\n").as_bytes())
            .map_err(|cause| error(cause.to_string()))?;
        file.sync_all().map_err(|cause| error(cause.to_string()))?;
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_operation_nonce_for_test(&mut self, nonce: Option<String>) {
        self.operation_nonce = nonce;
    }

    pub fn new(dir: PathBuf, run_id: String) -> Self {
        let (held_tx, _) = tokio::sync::broadcast::channel(64);
        let (receipt_tx, _) = tokio::sync::broadcast::channel(64);
        Self {
            dir,
            run_id,
            pid: std::process::id(),
            arms: Mutex::new(HashMap::new()),
            operation_nonce: None,
            receipt_lines: Mutex::new(HashMap::new()),
            held_tx,
            receipt_tx,
        }
    }

    /// Runner contract: the channel only exists through the private inherited
    /// env. Any other invocation (production/default runtime) is refused.
    pub fn from_env() -> Result<Self, String> {
        let dir = std::env::var("FERRYX_QA_BARRIER_DIR")
            .map_err(|_| "FERRYX_QA_BARRIER_DIR is not set".to_string())?;
        let run_id = std::env::var("FERRYX_QA_RUN_ID")
            .map_err(|_| "FERRYX_QA_RUN_ID is not set".to_string())?;
        let operation_nonce = std::env::var(OPERATION_ID_ENV).ok();
        Self::from_env_values(&dir, &run_id, operation_nonce.as_deref())
    }

    /// Pure core of [`Self::from_env`]: no process-global reads, so the boot
    /// decision is testable without mutating the shared environment.
    pub fn from_env_values(
        dir: &str,
        run_id: &str,
        operation_nonce: Option<&str>,
    ) -> Result<Self, String> {
        if dir.trim().is_empty() || run_id.trim().is_empty() {
            return Err("FERRYX_QA_BARRIER_DIR/FERRYX_QA_RUN_ID must be non-empty".into());
        }
        let operation_nonce = match operation_nonce {
            Some(value) if !value.trim().is_empty() => Some(value.to_string()),
            Some(_) => return Err(format!("{OPERATION_ID_ENV} must be non-empty when set")),
            None => None,
        };
        let dir = PathBuf::from(dir);
        if !dir.is_dir() {
            return Err(format!("barrier dir does not exist: {}", dir.display()));
        }
        let mut channel = Self::new(dir, run_id.to_string());
        channel.operation_nonce = operation_nonce;
        Ok(channel)
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn producer_pid(&self) -> u32 {
        self.pid
    }

    /// The private control directory this channel was built from. Producers used
    /// to re-read `FERRYX_QA_BARRIER_DIR` because the channel exposed no path
    /// accessor; this is the same value the channel itself reads and writes.
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Reads one runner->product command (`<name>.request.json`) for THIS run.
    ///
    /// The runner writes commands after launch, so no producer can read them at
    /// boot. A control that does not echo this channel's run AND operation nonces
    /// is never returned - exactly like a mismatched release control - so a stale
    /// or replayed command from another run cannot drive the product. The file is
    /// left untouched: the caller decides when a command was really serviced.
    pub fn take_command(&self, name: &str) -> Option<Value> {
        self.correlated_control(name, "request.json")
    }

    /// The runner's live-arm binding for one barrier (`<name>.bind.json`), read
    /// through the same nonce check as every other control. The runner binds a
    /// barrier to the session it really created (`bindBackendSession`), which no
    /// product observation can know in advance.
    pub fn take_bind(&self, name: &str) -> Option<Value> {
        self.correlated_control(name, "bind.json")
    }

    /// One control file, accepted only when it echoes this run's nonces.
    pub fn correlated_control(&self, name: &str, suffix: &str) -> Option<Value> {
        let text = std::fs::read_to_string(self.dir.join(format!("{name}.{suffix}"))).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        if value.get("runId").and_then(Value::as_str) != Some(self.run_id.as_str()) {
            return None;
        }
        let expected = self.operation_id()?;
        if value.get("operationId").and_then(Value::as_str) != Some(expected.as_str()) {
            return None;
        }
        Some(value)
    }

    /// Adopts the runner's live-arm binding for one barrier through the channel's
    /// own checked binding rule (concrete non-wildcard session, no conflict with an
    /// already bound target) and returns the bound session id.
    ///
    /// The installed target is never overwritten: a bind that conflicts with a
    /// target the product already bound is refused and reported, so a control file
    /// cannot redirect a barrier away from the session the product really owns.
    pub fn adopt_runner_bind(&self, name: &str) -> Result<String, String> {
        let bind = self
            .take_bind(name)
            .ok_or_else(|| format!("no correlated {name}.bind.json for this run"))?;
        let target = bind
            .get("targetBackendSessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let operation_id = self
            .operation_id()
            .ok_or_else(|| "no operation nonce for the runner bind".to_string())?;
        self.bind_target_session(name, &operation_id, &target)?;
        Ok(target)
    }

    /// Checks if an armed barrier targets a specific backend session ID.
    /// Explicitly rejects None => false: missing targetBackendSessionId does NOT match any pane!
    pub fn matches_target_session(&self, barrier_name: &str, session_id: &str) -> bool {
        match self.arms.lock().ok().and_then(|a| {
            a.get(barrier_name)
                .and_then(|s| s.target_backend_session_id.clone())
        }) {
            Some(ref target) => target == session_id,
            None => false,
        }
    }

    pub fn target_backend_session_id_for(&self, name: &str) -> Option<String> {
        self.arms
            .lock()
            .ok()?
            .get(name)
            .and_then(|s| s.target_backend_session_id.clone())
    }

    /// Checked live-arm binding:
    /// - targetRole must be predecessor or successor (never a session ID, no wildcard match)
    /// - identical duplicate allowed (returns existing bound ack)
    /// - conflict rejected (if already bound to different target_backend_session_id or different operation_id)
    /// - ACK only after installed
    pub fn bind_target_session(
        &self,
        name: &str,
        operation_id: &str,
        session_id: &str,
    ) -> Result<QaBoundAck, String> {
        if session_id.trim().is_empty() || session_id == "*" {
            return Err("target session id must be a concrete, non-wildcard session id".into());
        }
        let mut guard = self
            .arms
            .lock()
            .map_err(|_| "failed to lock barrier arms".to_string())?;
        let spec = guard
            .get_mut(name)
            .ok_or_else(|| format!("barrier '{name}' is not armed"))?;

        if let Some(ref role) = spec.target_role {
            if role != "predecessor" && role != "successor" {
                return Err("targetRole must be predecessor or successor only".into());
            }
        }

        if let Some(ref existing) = spec.target_backend_session_id {
            if existing == session_id && spec.operation_id == operation_id {
                // Identical duplicate allowed
                let ack = QaBoundAck {
                    name: name.to_string(),
                    run_id: self.run_id.clone(),
                    operation_id: operation_id.to_string(),
                    producer: PRODUCER_ID.to_string(),
                    producer_pid: self.pid,
                    target_backend_session_id: session_id.to_string(),
                    bound_at_ms: now_ms(),
                };
                return Ok(ack);
            }
            return Err(format!(
                "conflict: barrier '{name}' already bound to session '{existing}' (refusing '{session_id}')"
            ));
        }

        if spec.operation_id != operation_id {
            return Err(format!(
                "conflict: barrier operation mismatch: expected '{}', got '{operation_id}'",
                spec.operation_id
            ));
        }

        spec.target_backend_session_id = Some(session_id.to_string());

        let ack = QaBoundAck {
            name: name.to_string(),
            run_id: self.run_id.clone(),
            operation_id: operation_id.to_string(),
            producer: PRODUCER_ID.to_string(),
            producer_pid: self.pid,
            target_backend_session_id: session_id.to_string(),
            bound_at_ms: now_ms(),
        };

        // Write atomic bound-ack receipt file AFTER state is installed
        let ack_val = serde_json::to_value(&ack).map_err(|e| e.to_string())?;
        let filename = format!("{name}.bound-ack.json");
        write_json_atomic(&self.dir, &filename, &ack_val).map_err(|e| e.to_string())?;

        Ok(ack)
    }

    /// The runner stamps one operation nonce into every arm AND into the
    /// private env; emissions echo it. The env nonce is authoritative because a
    /// scenario that pre-arms no barrier has no arm to read it from.
    pub fn operation_id(&self) -> Option<String> {
        if let Some(nonce) = &self.operation_nonce {
            return Some(nonce.clone());
        }
        self.arms
            .lock()
            .ok()
            .and_then(|arms| arms.values().next().map(|s| s.operation_id.clone()))
    }

    /// Startup registration: scan pre-existing arm files (the runner arms
    /// BEFORE launch) and ack each one whose run nonce matches. A mismatched
    /// nonce arm is rejected (never acked, never holdable) so stale/replayed
    /// controls from another run cannot be honored.
    pub fn scan_and_ack_arms(&self) -> (Vec<String>, Vec<String>) {
        let mut acked = Vec::new();
        let mut rejected = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return (acked, rejected);
        };
        let mut arm_files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".arm.json"))
            })
            .collect();
        arm_files.sort();
        for path in arm_files {
            let name = path
                .file_stem()
                .and_then(|n| n.to_str())
                .map(|n| n.trim_end_matches(".arm").to_string())
                .unwrap_or_default();
            if path.is_symlink() {
                rejected.push(format!("{name}:symlink-disallowed"));
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                rejected.push(format!("{name}:unreadable"));
                continue;
            };
            let Ok(spec) = serde_json::from_str::<ArmSpec>(&text) else {
                rejected.push(format!("{name}:unparseable"));
                continue;
            };
            if spec.name != name {
                rejected.push(format!("{name}:name-mismatch"));
                continue;
            }
            if spec.run_id != self.run_id {
                rejected.push(format!("{}:run-nonce-mismatch", spec.name));
                continue;
            }
            if spec.operation_id.trim().is_empty() {
                rejected.push(format!("{name}:empty-operation-id"));
                continue;
            }
            let ack = json!({
                "name": spec.name,
                "runId": spec.run_id,
                "operationId": spec.operation_id,
                "producer": PRODUCER_ID,
                "producerPid": self.pid,
                "registeredAtMs": now_ms(),
            });
            if write_json_atomic(&self.dir, &format!("{}.armed-ack.json", spec.name), &ack).is_ok()
            {
                if let Ok(mut arms) = self.arms.lock() {
                    arms.insert(spec.name.clone(), spec);
                }
                acked.push(name);
            }
        }
        (acked, rejected)
    }

    pub fn spec(&self, name: &str) -> Option<ArmSpec> {
        self.arms.lock().ok()?.get(name).cloned()
    }

    /// Bounded, feature-gated watcher: resolves when the runner writes a
    /// release control whose name/run/operation identity matches this arm.
    /// Mismatched (stale/replayed/wrong-operation) controls are ignored; the
    /// deadline from the arm file bounds the wait so a lost release cancels
    /// the hold instead of parking the producer forever.
    pub async fn wait_for_release(&self, spec: &ArmSpec) -> ReleaseOutcome {
        let path = self.dir.join(format!("{}.release.json", spec.name));
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(spec.deadline_ms);
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(RELEASE_POLL_MS));
        loop {
            if let Ok(text) = tokio::fs::read_to_string(&path).await {
                if let Ok(control) = serde_json::from_str::<Value>(&text) {
                    let matches = control.get("name").and_then(Value::as_str) == Some(&spec.name)
                        && control.get("runId").and_then(Value::as_str) == Some(&spec.run_id)
                        && control.get("operationId").and_then(Value::as_str)
                            == Some(&spec.operation_id);
                    if matches {
                        return ReleaseOutcome::Released;
                    }
                    // A control with the wrong identity is rejected on record;
                    // the hold keeps waiting for the correlated release.
                    // The rejected-control record is a synchronous write; it runs on the
                    // blocking pool so this poll cadence never stalls a runtime worker.
                    let rejected_dir = self.dir.clone();
                    let rejected_file = format!("{}.rejected-control.json", spec.name);
                    let rejected_value = json!({
                        "runId": self.run_id,
                        "operationId": spec.operation_id,
                        "producer": PRODUCER_ID,
                        "producerPid": self.pid,
                        "rejectedAtMs": now_ms(),
                        "reason": "run-or-operation-identity-mismatch",
                    });
                    let _ = run_blocking(move || {
                        Ok(write_json_atomic(
                            &rejected_dir,
                            &rejected_file,
                            &rejected_value,
                        ))
                    })
                    .await;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return ReleaseOutcome::DeadlineExceeded;
            }
            ticker.tick().await;
        }
    }

    fn correlation(&self, spec: &ArmSpec) -> Value {
        json!({
            "runId": self.run_id,
            "operationId": spec.operation_id,
            "producer": PRODUCER_ID,
            "producerPid": self.pid,
        })
    }

    pub fn write_held(&self, spec: &ArmSpec, session_id: &str, stage: &str, extra: Value) {
        let mut payload = self.correlation(spec);
        payload["name"] = json!(spec.name);
        payload["sessionId"] = json!(session_id);
        payload["stage"] = json!(stage);
        payload["heldAtMs"] = json!(now_ms());
        if let (Value::Object(base), Value::Object(add)) = (&mut payload, extra) {
            for (k, v) in add {
                base.insert(k, v);
            }
        }
        let _ = write_json_atomic(&self.dir, &format!("{}.held.json", spec.name), &payload);
        let _ = self.held_tx.send(QaBarrierHeldEvent {
            name: spec.name.clone(),
            session_id: session_id.to_string(),
            stage: stage.to_string(),
            payload,
        });
    }

    /// Append one settlement line to `<name>.receipt.jsonl`, carrying the run
    /// and operation nonces plus producer identity.
    pub fn append_receipt(&self, name: &str, operation_id: &str, settlement: Value) {
        let mut payload = json!({
            "runId": self.run_id,
            "operationId": operation_id,
            "producer": PRODUCER_ID,
            "producerPid": self.pid,
            "settledAtMs": now_ms(),
        });
        if let (Value::Object(base), Value::Object(add)) = (&mut payload, settlement) {
            for (k, v) in add {
                base.insert(k, v);
            }
        }
        let line = format!("{}\n", payload.to_string());
        let path = self.dir.join(format!("{name}.receipt.jsonl"));
        let mut count = self
            .receipt_lines
            .lock()
            .ok()
            .and_then(|m| m.get(name).copied())
            .unwrap_or(0);
        // Re-read the existing line count so appends after a channel re-scan
        // still produce well-formed JSONL.
        if count == 0 {
            if let Ok(existing) = std::fs::read_to_string(&path) {
                count = existing.lines().filter(|l| !l.trim().is_empty()).count();
            }
        }
        use std::io::Write as _;
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        else {
            return;
        };
        if file.write_all(line.as_bytes()).is_ok() {
            let next_count = count + 1;
            if let Ok(mut lines) = self.receipt_lines.lock() {
                lines.insert(name.to_string(), next_count);
            }
            let _ = self.receipt_tx.send(QaBarrierReceiptEvent {
                name: name.to_string(),
                line_index: next_count,
                payload,
            });
        }
    }

    pub fn subscribe_held(&self) -> tokio::sync::broadcast::Receiver<QaBarrierHeldEvent> {
        self.held_tx.subscribe()
    }

    pub fn subscribe_receipts(&self) -> tokio::sync::broadcast::Receiver<QaBarrierReceiptEvent> {
        self.receipt_tx.subscribe()
    }

    pub async fn await_held_event(
        rx: &mut tokio::sync::broadcast::Receiver<QaBarrierHeldEvent>,
        expected_name: &str,
    ) -> QaBarrierHeldEvent {
        loop {
            match rx.recv().await {
                Ok(ev) if ev.name == expected_name => return ev,
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(e) => panic!("held event broadcast error: {e}"),
            }
        }
    }

    pub async fn await_receipt_event(
        rx: &mut tokio::sync::broadcast::Receiver<QaBarrierReceiptEvent>,
        expected_name: &str,
        expected_line: usize,
    ) -> Value {
        loop {
            match rx.recv().await {
                Ok(ev) if ev.name == expected_name && ev.line_index == expected_line => {
                    return ev.payload
                }
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(e) => panic!("receipt event broadcast error: {e}"),
            }
        }
    }

    /// `fixture-setup` settlement: enumerates the private fixture sessions the
    /// headless harness drives. Line 0 is what the runner awaits before any
    /// trigger.
    pub fn emit_fixture_setup(&self, sessions: &[&str]) {
        let Some(operation_id) = self.operation_id() else {
            return;
        };
        self.append_receipt(
            "fixture-setup",
            &operation_id,
            json!({
                "sessionId": sessions.first().copied().unwrap_or_default(),
                "sessions": sessions,
                "fixtureKind": "headless-diagnostic-classifier",
            }),
        );
    }

    /// `fixture-setup` settlement for the GUI lane: the real isolated-profile
    /// session inventory, one object per session as the runner's
    /// `validateFixtureSetup` requires, plus the audit of what this boot really
    /// created and what it could not. Returns false when the runner supplied no
    /// operation nonce, so a missing correlation is reported instead of writing
    /// an uncorrelatable line.
    pub fn emit_fixture_setup_from_sessions(
        &self,
        inventory: &GuiFixtureInventory,
        creation: &GuiFixtureCreation,
    ) -> bool {
        let Some(operation_id) = self.operation_id() else {
            return false;
        };
        let sessions = &inventory.sessions;
        let mut claimed: Vec<&str> = Vec::new();
        for session in sessions {
            if !claimed.contains(&session.kind.as_str()) {
                claimed.push(session.kind.as_str());
            }
        }
        self.append_receipt(
            "fixture-setup",
            &operation_id,
            json!({
                "sessionId": sessions
                    .first()
                    .map(|session| session.backend_session_id.clone())
                    .unwrap_or_default(),
                "sessions": sessions,
                "fixtureKind": "gui-session-inventory",
                // The audit of the construction attempt: what was asked for, what
                // was really built, what was refused, and how long it took. A kind
                // that could not be built is reported here instead of being
                // silently absent from `sessions`.
                "fixtureKindsRequested": creation
                    .requested
                    .iter()
                    .map(|kind| kind.as_str())
                    .collect::<Vec<_>>(),
                "fixtureKindsClaimed": claimed,
                "fixtureKindsUnsupported": creation
                    .unsupported
                    .iter()
                    .map(|(kind, hook)| json!({ "kind": kind.as_str(), "hook": hook }))
                    .collect::<Vec<_>>(),
                "fixtureCreationFailures": creation.failures,
                "fixtureCreationElapsedMs": creation.elapsed_ms,
                "fixtureClaimsRefused": inventory.refused,
                "sessionsNotRunning": inventory.not_running,
            }),
        );
        true
    }

    pub fn snapshot_json(snapshot: &PaneLivenessSnapshot) -> Value {
        serde_json::to_value(snapshot).unwrap_or(Value::Null)
    }

    pub fn evidence_missing_fields(snapshot: &PaneLivenessSnapshot) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if snapshot.daemon_epoch.is_none() {
            missing.push("daemonEpoch");
        }
        if snapshot.reader_paused.is_none() {
            missing.push("readerPaused");
        }
        if snapshot.kernel_stopped.is_none() {
            missing.push("kernelStopped");
        }
        if snapshot.suspended.is_none() {
            missing.push("suspended");
        }
        if snapshot.presentation_receipt_received.is_none() {
            missing.push("presentationReceiptReceived");
        }
        missing
    }
}


/// Startup registration outcome for the GUI lane.
pub struct GuiBarrierBoot {
    pub channel: Arc<QaBarrierChannel>,
    pub acked: Vec<String>,
    pub rejected: Vec<String>,
}

/// GUI-boot installation of the private QA barrier channel.
///
/// The pane-liveness runner launches the real GUI with no arguments and hands
/// the channel to the process through the private inherited env only. Every
/// normal launch (no such env) returns `None` and installs nothing, so no QA
/// surface is reachable without the `local-split-qa` feature and the runner's
/// env. Installing here is what makes the already-implemented feature-gated
/// producers reachable on the GUI path: the real backend-write stage
/// (`ipc/native_terminal.rs`) and the real native presentation coordinator
/// (`native_terminal/surface_host.rs`) both consult `active_channel()`.
pub fn install_for_gui_boot() -> Option<GuiBarrierBoot> {
    let channel = QaBarrierChannel::from_env().ok()?;
    install(channel);
    let channel = active_channel()?;
    let (acked, rejected) = channel.scan_and_ack_arms();
    Some(GuiBarrierBoot {
        channel,
        acked,
        rejected,
    })
}

/// One private fixture session observed in the GUI lane. Every field is a real
/// observation (the daemon's own session id / incarnation / epoch plus the
/// surface host's real collector snapshot); nothing is synthesized.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QaFixtureSession {
    pub backend_session_id: String,
    pub kind: String,
    /// The kernel probe the `externally-stopped` kind was classified from, and
    /// only then: the runner's fixture validator requires `stopped` evidence on
    /// that kind, so an idle/source session must not carry a probe state it does
    /// not have.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_probe_state: Option<String>,
    pub ownership_receipt: Value,
}


/// The real isolated-profile inventory one `fixture-setup` settlement reports.
#[derive(Debug, Clone, Default)]
pub struct GuiFixtureInventory {
    pub sessions: Vec<QaFixtureSession>,
    /// Intended kinds the daemon's own reply refused to support, named with the
    /// missing evidence: a refused claim is reported, never silently downgraded
    /// and never replaced by an invented session.
    pub refused: Vec<String>,
    /// Listed sessions the daemon does not report running: observed, never claimed
    /// as a fixture.
    pub not_running: Vec<String>,
}

impl GuiFixtureInventory {
    /// An observed inventory with no claim refusals, for callers that have no
    /// creation step (and for the settlement tests).
    pub fn from_sessions(sessions: Vec<QaFixtureSession>) -> Self {
        Self {
            sessions,
            ..Default::default()
        }
    }
}

/// The evidence one fixture kind claim rests on. Every variant names a fact this
/// process really observed; there is no "assumed" basis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureKindBasis {
    /// The daemon reports the session running.
    DaemonRunning,
    /// This QA boot created the session through the real local-split create path.
    QaLocalSplitCreate,
    /// The daemon reports the session running, its reader unpaused, its process
    /// not kernel-stopped and not suspended.
    DaemonIdleFacts,
    /// The same facts, plus the surface host's own observation of no pending
    /// render for this session.
    DaemonIdleFactsAndSurfaceHost,
    /// The kernel reports the process stopped and the daemon's own lifecycle
    /// registry does not own that stop.
    KernelStopUnowned,
}

impl FixtureKindBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DaemonRunning => "daemon-reports-running",
            Self::QaLocalSplitCreate => "qa-local-split-create",
            Self::DaemonIdleFacts => "daemon-idle-facts",
            Self::DaemonIdleFactsAndSurfaceHost => "daemon-idle-facts+surface-host",
            Self::KernelStopUnowned => "kernel-stop-unowned",
        }
    }
}

/// One running session's honest fixture classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixtureClassification {
    pub kind: &'static str,
    pub basis: FixtureKindBasis,
    /// Set only for `externally-stopped`: the runner's validator requires
    /// `stopped` evidence on that kind, so no other kind may carry a probe state.
    pub stop_probe_state: Option<&'static str>,
    /// Set when an intended kind had to be refused, naming the missing evidence.
    pub refusal: Option<&'static str>,
}

/// Classifies one running session for `fixture-setup`.
///
/// `intended` is the kind this QA boot really established for the session (the
/// local-split create reply for `created`, the spawn reply for `source`/`idle`).
/// It is provenance, not evidence: an observation the daemon really reported

/// What the QA boot really established for the fixture, and what it could not.
///
/// `assignments` is provenance, not evidence: the settlement still re-reads the
/// daemon's own reply about each session and refuses any claim that reply does
/// not support.
#[derive(Debug, Clone, Default)]
pub struct GuiFixtureCreation {
    /// The kinds the runner asked for (`FERRYX_QA_FIXTURE_KINDS`).
    pub requested: Vec<QaFixtureKind>,
    /// Session id -> the kind this boot really created it as.
    pub assignments: Vec<(String, QaFixtureKind)>,
    /// Kinds this lane cannot construct, each with the exact hook it needs.
    pub unsupported: Vec<(QaFixtureKind, &'static str)>,
    /// Real creation failures, with the daemon's own error.
    pub failures: Vec<String>,
    /// Wall time the creation step spent, so the runner's budget question is
    /// answered with a measurement instead of an estimate.
    pub elapsed_ms: u64,
}

impl GuiFixtureCreation {
    /// The kind this boot really created the session as, if it created it.
    pub fn assigned_kind(&self, session_id: &str) -> Option<QaFixtureKind> {
        self.assignments
            .iter()
            .find(|(id, _)| id == session_id)
            .map(|(_, kind)| *kind)
    }
}

/// Outcome of the GUI-lane `fixture-setup` settlement.
pub struct GuiFixtureSetupOutcome {
    pub emitted: bool,
    pub sessions: Vec<QaFixtureSession>,
    pub creation: GuiFixtureCreation,
}


pub fn verdict_str(verdict: PaneLivenessVerdict) -> String {
    // Runner contract: the frozen scenario asserts the PascalCase variant
    // names (`BlockedInIpcWrite`, `BlockedInPresentation`, `Idle`, ...).
    // `PaneLivenessVerdict` itself serializes SCREAMING_SNAKE on the wire;
    // the embedded `snapshot` object keeps that casing, the classifier
    // verdict field uses the runner's.
    format!("{verdict:?}")
}

// ---------------------------------------------------------------------------
// Off-runtime wrappers for this module's synchronous writers.
//
// Every writer below (`append_receipt`, `write_held`, `bind_target_session`,
// `emit_fixture_setup_from_sessions`, `scan_and_ack_arms`) performs synchronous
// file I/O and keeps its sync signature for its genuinely synchronous callers
// (the render path, the GUI boot entry, the headless lane that builds its own
// runtime). Async producers await the wrapper instead, so the write never runs
// on a worker of the runtime that serves them. Each wrapper preserves its sync
// sibling's own tolerances exactly: same file, same JSON, same discard shapes.
// ---------------------------------------------------------------------------

/// Off-runtime receipt append. Mirrors the private wrapper in
/// `terminal/qa_liveness.rs`.
pub async fn append_receipt_off_runtime(
    channel: &Arc<QaBarrierChannel>,
    name: &str,
    operation_id: &str,
    settlement: Value,
) {
    let channel = Arc::clone(channel);
    let name = name.to_string();
    let operation_id = operation_id.to_string();
    // The sync append already tolerates every failure by returning without a
    // line; a failed blocking hop is the same non-event, never a fabricated
    // receipt.
    let _ = crate::task::spawn_blocking(move || {
        channel.append_receipt(&name, &operation_id, settlement)
    })
    .await;
}

/// Off-runtime held-record emission (`<name>.held.json` plus the in-process
/// broadcast). The broadcast still fires from the blocking task, so the
/// ordering "file written, then event published" is the sync one.
pub async fn write_held_off_runtime(
    channel: &Arc<QaBarrierChannel>,
    spec: &ArmSpec,
    session_id: &str,
    stage: &str,
    extra: Value,
) {
    let channel = Arc::clone(channel);
    let spec = spec.clone();
    let session_id = session_id.to_string();
    let stage = stage.to_string();
    // `write_held` returns `()` and already discards its own write error.
    let _ = crate::task::spawn_blocking(move || {
        channel.write_held(&spec, &session_id, &stage, extra)
    })
    .await;
}

/// Off-runtime arm binding. A failed blocking hop is reported as a refusal
/// (the sync fn's own `Err` shape for an unarmed or conflicting barrier), never
/// as a bound ack: the caller treats `Err` as "not bound".
pub async fn bind_target_session_off_runtime(
    channel: &Arc<QaBarrierChannel>,
    name: &str,
    operation_id: &str,
    session_id: &str,
) -> Result<QaBoundAck, String> {
    let channel = Arc::clone(channel);
    let name = name.to_string();
    let operation_id = operation_id.to_string();
    let session_id = session_id.to_string();
    match crate::task::spawn_blocking(move || {
        channel.bind_target_session(&name, &operation_id, &session_id)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(format!("bind_target_session blocking hop failed: {error}")),
    }
}

/// Off-runtime runner-bind adoption. The sync fn reads the runner's
/// `<name>.bind.json` with a synchronous read and then writes the bound-ack file
/// through `bind_target_session`; both run on the blocking pool here. A hop that
/// cannot complete is reported as a refusal (the same `Err` shape the sync fn
/// returns for an uncorrelated or conflicting bind), never as an adopted bind.
pub async fn adopt_runner_bind_off_runtime(
    channel: &Arc<QaBarrierChannel>,
    name: &str,
) -> Result<String, String> {
    let channel = Arc::clone(channel);
    let name = name.to_string();
    match crate::task::spawn_blocking(move || channel.adopt_runner_bind(&name)).await {
        Ok(result) => result,
        Err(error) => Err(format!("adopt_runner_bind blocking hop failed: {error}")),
    }
}

/// Runs QA evidence I/O off the caller's thread, using an ambient Tokio blocking pool when
/// available or a plain background thread when called outside a Tokio runtime.
pub fn run_off_runtime(task: impl FnOnce() + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(crate::task::boxed_job(task));
    } else {
        std::thread::spawn(task);
    }
}

/// Off-runtime GUI `fixture-setup` settlement. The inventory and the creation
/// audit are cloned into the blocking task because the caller still reports
/// both after the settlement.
pub async fn emit_fixture_setup_from_sessions_off_runtime(
    channel: &Arc<QaBarrierChannel>,
    inventory: &GuiFixtureInventory,
    creation: &GuiFixtureCreation,
) -> bool {
    let channel = Arc::clone(channel);
    let inventory = inventory.clone();
    let creation = creation.clone();
    match crate::task::spawn_blocking(move || {
        channel.emit_fixture_setup_from_sessions(&inventory, &creation)
    })
    .await
    {
        Ok(emitted) => emitted,
        // A hop that cannot complete emitted no settlement: the same `false`
        // the sync fn returns when no operation nonce correlates the line.
        Err(_) => false,
    }
}

/// Off-runtime startup arm scan (both a directory read and the armed-ack
/// writes). A hop that cannot complete yields the same tuple the sync fn
/// produces when it cannot read the control directory at all (`:663-665`):
/// nothing acked, nothing rejected. The daemon then holds no barrier instead of
/// assuming one was armed, which fails toward not-holding, never toward a pass.
pub async fn scan_and_ack_arms_off_runtime(
    channel: &Arc<QaBarrierChannel>,
) -> (Vec<String>, Vec<String>) {
    let channel = Arc::clone(channel);
    match crate::task::spawn_blocking(move || channel.scan_and_ack_arms()).await {
        Ok(result) => result,
        Err(_) => (Vec::new(), Vec::new()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QaWriteApplied {
    pub session_id: String,
    pub seq: u64,
}

/// Uncertain-write fixture: armed per session id, it holds the WriteOk of a remote write
/// after the write op completed (the bytes reached the remote PTY) until released. The
/// client therefore never learns the write was applied, which is exactly the state in
/// which a resend would duplicate input.
pub struct QaWriteAckHold {
    armed: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    seq: std::sync::atomic::AtomicU64,
    applied_tx: tokio::sync::broadcast::Sender<QaWriteApplied>,
}

impl QaWriteAckHold {
    pub fn new() -> Self {
        let (applied_tx, _) = tokio::sync::broadcast::channel(64);
        Self {
            armed: Mutex::new(HashMap::new()),
            seq: std::sync::atomic::AtomicU64::new(0),
            applied_tx,
        }
    }

    pub fn arm(&self, session_id: &str) {
        if let Ok(mut armed) = self.armed.lock() {
            armed.insert(session_id.to_string(), Arc::new(tokio::sync::Notify::new()));
        }
    }

    /// Releases (and disarms) a held acknowledgement. Returns false when nothing was armed.
    pub fn release(&self, session_id: &str) -> bool {
        let release = self
            .armed
            .lock()
            .ok()
            .and_then(|mut armed| armed.remove(session_id));
        match release {
            Some(notify) => {
                notify.notify_one();
                true
            }
            None => false,
        }
    }

    pub fn subscribe_applied(&self) -> tokio::sync::broadcast::Receiver<QaWriteApplied> {
        self.applied_tx.subscribe()
    }

    /// Called after the write op completed. When armed, emits write-applied and returns the
    /// release signal the caller parks on before sending WriteOk; unarmed returns None.
    pub fn applied(&self, session_id: &str) -> Option<Arc<tokio::sync::Notify>> {
        let release = self.armed.lock().ok()?.get(session_id).cloned()?;
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let _ = self.applied_tx.send(QaWriteApplied {
            session_id: session_id.to_string(),
            seq,
        });
        if let Some(channel) = active_channel() {
            channel.emit_write_applied(session_id, seq);
        }
        Some(release)
    }
}

impl Default for QaWriteAckHold {
    fn default() -> Self {
        Self::new()
    }
}

static WRITE_ACK_HOLD: std::sync::OnceLock<QaWriteAckHold> = std::sync::OnceLock::new();

/// The process-wide hold the daemon's RemoteWrite arms consult.
pub fn write_ack_hold() -> &'static QaWriteAckHold {
    WRITE_ACK_HOLD.get_or_init(QaWriteAckHold::new)
}

/// The listener-stall arm for this run that no matching release has ended yet. The runner arms
/// it while the daemon runs (`<barrier>/daemon-listener-stall.arm.json`), so it is read on every
/// connection rather than only by the startup scan; an arm from another run is ignored.
pub fn pending_listener_stall(dir: &std::path::Path, run_id: &str) -> Option<ArmSpec> {
    let text =
        std::fs::read_to_string(dir.join(format!("{LISTENER_STALL_BARRIER}.arm.json"))).ok()?;
    let spec: ArmSpec = serde_json::from_str(&text).ok()?;
    if spec.name != LISTENER_STALL_BARRIER
        || spec.run_id != run_id
        || spec.operation_id.trim().is_empty()
    {
        return None;
    }
    let released =
        std::fs::read_to_string(dir.join(format!("{LISTENER_STALL_BARRIER}.release.json")))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|control| {
                control.get("name").and_then(Value::as_str) == Some(LISTENER_STALL_BARRIER)
                    && control.get("runId").and_then(Value::as_str) == Some(run_id)
                    && control.get("operationId").and_then(Value::as_str)
                        == Some(spec.operation_id.as_str())
            });
    (!released).then_some(spec)
}

/// QaFixtureKind::DaemonListenerStall: when armed, parks the caller (a freshly accepted daemon
/// connection, before it reads the handshake) until the matching release or the arm's deadline.
/// Returns `None` when nothing is armed, so the connection proceeds at once.
pub async fn hold_listener_stall(channel: &Arc<QaBarrierChannel>) -> Option<ReleaseOutcome> {
    let dir = channel.dir.clone();
    let run_id = channel.run_id.clone();
    let spec = run_blocking(move || Ok(pending_listener_stall(&dir, &run_id)))
        .await
        .ok()??;
    // Held record and receipt are file writes: keep them off this runtime worker.
    write_held_off_runtime(
        channel,
        &spec,
        "",
        "handshake-stalled",
        json!({ "deadlineMs": spec.deadline_ms }),
    )
    .await;
    let outcome = channel.wait_for_release(&spec).await;
    append_receipt_off_runtime(
        channel,
        LISTENER_STALL_BARRIER,
        &spec.operation_id,
        json!({ "outcome": outcome.as_str() }),
    )
    .await;
    Some(outcome)
}

/// Daemon hook: the listener stall of the installed QA channel, if any.
pub async fn daemon_listener_stall_gate() {
    if let Some(channel) = active_channel() {
        hold_listener_stall(&channel).await;
    }
}

impl QaBarrierChannel {
    /// Arms QaWriteAckHold for one session through the QA channel.
    pub fn arm_write_ack_hold(&self, session_id: &str) {
        write_ack_hold().arm(session_id);
    }

    pub fn release_write_ack_hold(&self, session_id: &str) -> bool {
        write_ack_hold().release(session_id)
    }

    fn emit_write_applied(&self, session_id: &str, seq: u64) {
        let payload = json!({ "name": "write-applied", "sessionId": session_id, "seq": seq,
            "runId": self.run_id, "producerPid": self.pid, "heldAtMs": now_ms() });
        let _ = self.held_tx.send(QaBarrierHeldEvent {
            name: "write-applied".to_string(),
            session_id: session_id.to_string(),
            stage: "write-applied".to_string(),
            payload,
        });
    }
}


#[cfg(test)]
mod write_ack_hold_tests {
    use super::*;

    #[test]
    fn listener_stall_parses_as_a_daemon_wide_fixture_kind() {
        let kind = QaFixtureKind::parse(LISTENER_STALL_BARRIER).unwrap();
        assert_eq!(kind, QaFixtureKind::DaemonListenerStall);
        assert_eq!(kind.as_str(), LISTENER_STALL_BARRIER);
        assert!(
            matches!(kind.creation(), FixtureCreation::Unsupported(hook) if hook.contains("daemon-listener-stall.arm.json"))
        );
    }

    fn write_control(
        dir: &std::path::Path,
        suffix: &str,
        run_id: &str,
        operation_id: &str,
        extra: Value,
    ) {
        let mut value =
            json!({ "name": LISTENER_STALL_BARRIER, "runId": run_id, "operationId": operation_id });
        if let (Value::Object(base), Value::Object(add)) = (&mut value, extra) {
            base.extend(add);
        }
        std::fs::write(
            dir.join(format!("{LISTENER_STALL_BARRIER}.{suffix}")),
            value.to_string(),
        )
        .unwrap();
    }

    #[test]
    fn listener_stall_is_armed_only_by_this_run_and_until_its_release() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        assert!(
            pending_listener_stall(dir, "run-1").is_none(),
            "no arm, no stall"
        );
        write_control(dir, "arm.json", "run-OTHER", "op-1", json!({}));
        assert!(
            pending_listener_stall(dir, "run-1").is_none(),
            "another run's arm is ignored"
        );
        write_control(
            dir,
            "arm.json",
            "run-1",
            "op-1",
            json!({ "deadlineMs": 90_000 }),
        );
        let spec = pending_listener_stall(dir, "run-1").expect("armed");
        assert_eq!(spec.deadline_ms, 90_000);
        write_control(dir, "release.json", "run-1", "op-OTHER", json!({}));
        assert!(
            pending_listener_stall(dir, "run-1").is_some(),
            "a wrong-operation release does not disarm"
        );
        write_control(dir, "release.json", "run-1", "op-1", json!({}));
        assert!(
            pending_listener_stall(dir, "run-1").is_none(),
            "the matching release ends the stall"
        );
    }

    #[tokio::test]
    async fn listener_stall_holds_the_handshake_until_release() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        write_control(
            &dir,
            "arm.json",
            "run-1",
            "op-1",
            json!({ "deadlineMs": 10_000 }),
        );
        let channel = Arc::new(QaBarrierChannel::new(dir.clone(), "run-1".to_string()));
        let mut held = channel.subscribe_held();
        let gate = tokio::spawn({
            let channel = Arc::clone(&channel);
            async move { hold_listener_stall(&channel).await }
        });
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), held.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.name, LISTENER_STALL_BARRIER);
        assert_eq!(event.stage, "handshake-stalled");
        assert!(dir
            .join(format!("{LISTENER_STALL_BARRIER}.held.json"))
            .exists());
        assert!(!gate.is_finished(), "nothing released the stall yet");
        write_control(&dir, "release.json", "run-1", "op-1", json!({}));
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), gate)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, Some(ReleaseOutcome::Released));
        // Released: later connections pass straight through.
        assert_eq!(hold_listener_stall(&channel).await, None);
    }

    #[tokio::test]
    async fn unarmed_write_is_not_held() {
        let hold = QaWriteAckHold::new();
        let mut applied = hold.subscribe_applied();
        assert!(hold.applied("s1").is_none());
        assert!(applied.try_recv().is_err());
        assert!(!hold.release("s1"));
    }

    #[tokio::test]
    async fn armed_write_emits_applied_then_parks_until_released() {
        let hold = Arc::new(QaWriteAckHold::new());
        hold.arm("s1");
        let mut applied = hold.subscribe_applied();
        let release = hold.applied("s1").expect("armed write must be held");
        let event = applied.recv().await.unwrap();
        assert_eq!(
            event,
            QaWriteApplied {
                session_id: "s1".into(),
                seq: 1
            }
        );
        // Other sessions are untouched.
        assert!(hold.applied("s2").is_none());
        let parked = tokio::spawn(async move { release.notified().await });
        assert!(!parked.is_finished());
        assert!(hold.release("s1"));
        tokio::time::timeout(std::time::Duration::from_secs(5), parked)
            .await
            .unwrap()
            .unwrap();
        // Release disarms: the next write passes straight through.
        assert!(hold.applied("s1").is_none());
    }

    #[tokio::test]
    async fn release_before_park_is_not_lost() {
        let hold = QaWriteAckHold::new();
        hold.arm("s1");
        let release = hold.applied("s1").unwrap();
        assert!(hold.release("s1"));
        tokio::time::timeout(std::time::Duration::from_secs(5), release.notified())
            .await
            .unwrap();
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    const TEST_RUN_ID: &str = "qa-run-test";
    const TEST_OPERATION_ID: &str = "qa-op-test";

    fn arm(dir: &std::path::Path, name: &str, run_id: &str, operation_id: &str) {
        std::fs::write(
            dir.join(format!("{name}.arm.json")),
            serde_json::to_string_pretty(&json!({
                "name": name,
                "runId": run_id,
                "operationId": operation_id,
                "deadlineMs": 5_000,
                "plan": null,
                "armedAt": "2026-10-03T00:00:00.000Z",
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn release(dir: &std::path::Path, name: &str, run_id: &str, operation_id: &str) {
        std::fs::write(
            dir.join(format!("{name}.release.json")),
            serde_json::to_string_pretty(&json!({
                "name": name,
                "runId": run_id,
                "operationId": operation_id,
                "releasedAt": "2026-10-03T00:00:01.000Z",
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn read_lines(dir: &std::path::Path, name: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(dir.join(format!("{name}.receipt.jsonl"))).unwrap();
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    // Startup registration race: arms written BEFORE the channel starts are
    // all acked; a wrong-nonce arm is never acked and never holdable.
    #[test]
    fn startup_scan_acks_prearmed_barriers_and_rejects_wrong_nonce() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
        arm(
            &dir,
            PRESENTATION_BARRIER,
            "qa-run-OTHER",
            TEST_OPERATION_ID,
        );

        let channel = QaBarrierChannel::new(dir.clone(), TEST_RUN_ID.to_string());
        let (acked, rejected) = channel.scan_and_ack_arms();

        assert_eq!(acked, vec![WRITE_BARRIER.to_string()]);
        assert_eq!(
            rejected,
            vec![format!("{}:run-nonce-mismatch", PRESENTATION_BARRIER)]
        );
        let ack: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("{WRITE_BARRIER}.armed-ack.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(ack["runId"], json!(TEST_RUN_ID));
        assert_eq!(ack["operationId"], json!(TEST_OPERATION_ID));
        assert_eq!(ack["producer"], json!(PRODUCER_ID));
        assert!(ack["producerPid"].as_u64().is_some());
        assert!(!dir
            .join(format!("{PRESENTATION_BARRIER}.armed-ack.json"))
            .exists());
        // The rejected arm is not registered, so it can never be held.
        assert!(channel.spec(PRESENTATION_BARRIER).is_none());
    }

    // A release control with the wrong run or operation identity is ignored;
    // only the correlated control releases the hold.
    #[tokio::test(start_paused = true)]
    async fn release_requires_matching_run_and_operation_identity() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
        let channel = QaBarrierChannel::new(dir.clone(), TEST_RUN_ID.to_string());
        channel.scan_and_ack_arms();
        let spec = channel.spec(WRITE_BARRIER).unwrap();

        release(&dir, WRITE_BARRIER, TEST_RUN_ID, "qa-op-OTHER");
        let held = tokio::task::spawn(async move { channel.wait_for_release(&spec).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !held.is_finished(),
            "wrong-operation release must be ignored"
        );
        release(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
        assert_eq!(
            held.await.unwrap(),
            ReleaseOutcome::Released,
            "correlated release must settle the hold"
        );
        assert!(dir
            .join(format!("{WRITE_BARRIER}.rejected-control.json"))
            .exists());
    }

    // Bounded cancellation: without a release the hold returns at the arm
    // deadline instead of parking the producer forever.
    #[tokio::test(start_paused = true)]
    async fn hold_deadline_bounds_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{WRITE_BARRIER}.arm.json")),
            serde_json::to_string(&json!({
                "name": WRITE_BARRIER,
                "runId": TEST_RUN_ID,
                "operationId": TEST_OPERATION_ID,
                "deadlineMs": 1_000,
            }))
            .unwrap(),
        )
        .unwrap();
        let channel = QaBarrierChannel::new(dir.clone(), TEST_RUN_ID.to_string());
        channel.scan_and_ack_arms();
        let spec = channel.spec(WRITE_BARRIER).unwrap();
        let started = tokio::time::Instant::now();
        assert_eq!(
            channel.wait_for_release(&spec).await,
            ReleaseOutcome::DeadlineExceeded
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(1_000),
            "deadline must bound the wait"
        );
    }

    // Fixture settlement line 0 carries the full correlation triple.
    #[test]
    fn fixture_setup_receipt_carries_correlation() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
        let channel = QaBarrierChannel::new(dir.clone(), TEST_RUN_ID.to_string());
        channel.scan_and_ack_arms();
        channel.emit_fixture_setup(&["qa-a", "qa-b"]);
        let lines = read_lines(&dir, "fixture-setup");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["runId"], json!(TEST_RUN_ID));
        assert_eq!(lines[0]["operationId"], json!(TEST_OPERATION_ID));
        assert_eq!(lines[0]["producer"], json!(PRODUCER_ID));
        assert!(lines[0]["producerPid"].as_u64().is_some());
        assert_eq!(lines[0]["sessions"], json!(["qa-a", "qa-b"]));
    }

    // No env/channel: active_channel stays None; the production write path is
    // untouched (also asserted in the native_terminal writer tests).
    #[test]
    fn channel_absent_without_install() {
        deactivate();
        assert!(active_channel().is_none());
    }

    // The GUI boot path must install nothing unless the runner handed the
    // process a private barrier dir through the inherited env. `from_env_values`
    // is the pure core of that decision, so no test mutates the shared process
    // environment (and cannot race a neighbouring test).
    #[test]
    fn gui_boot_install_requires_the_private_runner_env() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        let dir_str = dir.to_str().unwrap();

        // No barrier dir: no channel, therefore no QA surface at all.
        assert!(QaBarrierChannel::from_env_values("", TEST_RUN_ID, None).is_err());
        assert!(QaBarrierChannel::from_env_values(dir_str, "", None).is_err());
        // A dir the runner never created is refused rather than installed.
        assert!(QaBarrierChannel::from_env_values(
            "/definitely/not/a/barrier/dir",
            TEST_RUN_ID,
            None
        )
        .is_err());
        // A non-empty operation nonce is mandatory once the key is present.
        assert!(QaBarrierChannel::from_env_values(dir_str, TEST_RUN_ID, Some("   ")).is_err());

        // Runner env present: installed, and the env nonce is the correlation
        // identity for a scenario that pre-arms no barrier.
        let channel =
            QaBarrierChannel::from_env_values(dir_str, TEST_RUN_ID, Some(TEST_OPERATION_ID))
                .expect("runner env installs the channel");
        assert_eq!(channel.run_id(), TEST_RUN_ID);
        assert_eq!(channel.operation_id(), Some(TEST_OPERATION_ID.to_string()));
        assert_eq!(channel.producer_pid(), std::process::id());

        // Headless path unchanged: the arm's nonce still resolves when the env
        // carries none.
        arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
        let from_arm = QaBarrierChannel::from_env_values(dir_str, TEST_RUN_ID, None)
            .expect("runner env without the optional nonce still installs");
        from_arm.scan_and_ack_arms();
        assert_eq!(from_arm.operation_id(), Some(TEST_OPERATION_ID.to_string()));
    }

    // GUI-lane fixture inventory: only the sessions that really exist are
    // reported, and a scenario with no barrier still settles a correlatable
    // line because the env nonce is authoritative.
    #[test]
    fn gui_fixture_setup_reports_real_sessions_only() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        // No arm is written: this is the split-cancel / suspension-ownership /
        // stale-binding shape, where only the env nonce can correlate.
        let channel = QaBarrierChannel::from_env_values(
            dir.to_str().unwrap(),
            TEST_RUN_ID,
            Some(TEST_OPERATION_ID),
        )
        .unwrap();

        // Zero observed sessions must still settle truthfully: an empty
        // inventory, never an invented fixture.
        assert!(channel.emit_fixture_setup_from_sessions(
            &GuiFixtureInventory::from_sessions(Vec::new()),
            &GuiFixtureCreation::default()
        ));
        let empty = read_lines(&dir, "fixture-setup");
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0]["sessions"], json!([]));
        assert_eq!(empty[0]["runId"], json!(TEST_RUN_ID));
        assert_eq!(empty[0]["operationId"], json!(TEST_OPERATION_ID));
        assert_eq!(empty[0]["producer"], json!(PRODUCER_ID));

        let observed = vec![
            QaFixtureSession {
                backend_session_id: "pty-real-1".to_string(),
                kind: "idle".to_string(),
                stop_probe_state: None,
                ownership_receipt: json!({"backendSessionId": "pty-real-1", "daemonEpoch": "42"}),
            },
            QaFixtureSession {
                backend_session_id: "pty-real-2".to_string(),
                kind: "source".to_string(),
                stop_probe_state: None,
                ownership_receipt: json!({"backendSessionId": "pty-real-2", "incarnation": "inc-2"}),
            },
            QaFixtureSession {
                backend_session_id: "pty-real-3".to_string(),
                kind: "externally-stopped".to_string(),
                stop_probe_state: Some("stopped".to_string()),
                ownership_receipt: json!({
                    "backendSessionId": "pty-real-3",
                    "kernelStopped": true,
                    "registrySuspended": false,
                }),
            },
        ];
        assert!(channel.emit_fixture_setup_from_sessions(
            &GuiFixtureInventory::from_sessions(observed.clone()),
            &GuiFixtureCreation::default()
        ));
        let lines = read_lines(&dir, "fixture-setup");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["sessionId"], json!("pty-real-1"));
        assert_eq!(lines[1]["fixtureKind"], json!("gui-session-inventory"));
        assert_eq!(
            lines[1]["sessions"][0]["backendSessionId"],
            json!("pty-real-1")
        );
        assert_eq!(lines[1]["sessions"][0]["kind"], json!("idle"));
        assert_eq!(
            lines[1]["sessions"][1]["ownershipReceipt"]["incarnation"],
            json!("inc-2")
        );
        assert_eq!(lines[1]["sessions"][2]["kind"], json!("externally-stopped"));
        assert_eq!(lines[1]["sessions"][2]["stopProbeState"], json!("stopped"));
        // Only the externally-stopped session carries a stop probe, so the
        // runner's externally-stopped validator can never be satisfied by an
        // idle/source session.
        assert!(lines[1]["sessions"][0].get("stopProbeState").is_none());
        assert!(lines[1]["sessions"][1].get("stopProbeState").is_none());
        // The kinds the product cannot attest are never claimed.
        for line in &lines {
            for session in line["sessions"].as_array().unwrap() {
                let kind = session["kind"].as_str().unwrap();
                assert!(
                    matches!(kind, "idle" | "source" | "externally-stopped"),
                    "GUI inventory must not fabricate fixture kinds: {kind}"
                );
            }
        }

        // Without a correlation identity the line is refused instead of
        // written uncorrelatable.
        let uncorrelated = QaBarrierChannel::new(dir.clone(), TEST_RUN_ID.to_string());
        assert!(!uncorrelated.emit_fixture_setup_from_sessions(
            &GuiFixtureInventory::from_sessions(observed.clone()),
            &GuiFixtureCreation::default()
        ));
        assert_eq!(read_lines(&dir, "fixture-setup").len(), 2);
    }

    // The command consumer: only a control that echoes THIS run's nonces is
    // returned, so a stale or replayed command from another run cannot drive the
    // product - the same rule the release controls already enforce.
    #[test]
    fn take_command_honors_the_run_and_operation_nonces() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        let channel = QaBarrierChannel::from_env_values(
            dir.to_str().unwrap(),
            TEST_RUN_ID,
            Some(TEST_OPERATION_ID),
        )
        .unwrap();
        assert_eq!(channel.dir(), dir.as_path());

        let name = "trigger-stale-binding";
        let command = |run_id: &str, operation_id: &str| {
            json!({
                "name": name,
                "runId": run_id,
                "operationId": operation_id,
                "issuedAt": "2026-10-04T00:00:00.000Z",
                "mutateField": "attemptGeneration",
            })
        };

        assert!(channel.take_command(name).is_none(), "no command file yet");
        std::fs::write(
            dir.join(format!("{name}.request.json")),
            serde_json::to_string(&command("qa-run-OTHER", TEST_OPERATION_ID)).unwrap(),
        )
        .unwrap();
        assert!(
            channel.take_command(name).is_none(),
            "another run's command is refused"
        );
        std::fs::write(
            dir.join(format!("{name}.request.json")),
            serde_json::to_string(&command(TEST_RUN_ID, "qa-op-OTHER")).unwrap(),
        )
        .unwrap();
        assert!(
            channel.take_command(name).is_none(),
            "another operation's command is refused"
        );
        std::fs::write(
            dir.join(format!("{name}.request.json")),
            serde_json::to_string(&command(TEST_RUN_ID, TEST_OPERATION_ID)).unwrap(),
        )
        .unwrap();
        let taken = channel.take_command(name).expect("correlated command");
        assert_eq!(taken["mutateField"], json!("attemptGeneration"));
        assert_eq!(taken["issuedAt"], json!("2026-10-04T00:00:00.000Z"));
        // Reading is not consuming: the caller decides when a command is served.
        assert!(channel.take_command(name).is_some());
        assert!(dir.join(format!("{name}.request.json")).exists());
    }

    // The runner's live-arm binding: adopted only when it is correlated, concrete
    // and does not conflict with a target the product already bound.
    #[test]
    fn runner_bind_is_adopted_only_when_correlated_and_unconflicted() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        arm(&dir, PRESENTATION_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
        let channel = QaBarrierChannel::from_env_values(
            dir.to_str().unwrap(),
            TEST_RUN_ID,
            Some(TEST_OPERATION_ID),
        )
        .unwrap();
        channel.scan_and_ack_arms();

        let bind = |run_id: &str, operation_id: &str, target: &str| {
            json!({
                "name": PRESENTATION_BARRIER,
                "runId": run_id,
                "operationId": operation_id,
                "targetBackendSessionId": target,
                "clientRequestId": null,
                "boundAt": "2026-10-04T00:00:00.000Z",
            })
        };
        let write_bind = |value: &Value| {
            std::fs::write(
                dir.join(format!("{PRESENTATION_BARRIER}.bind.json")),
                serde_json::to_string(value).unwrap(),
            )
            .unwrap();
        };

        // No bind file: the barrier stays unbound and the caller reports it.
        assert!(channel.adopt_runner_bind(PRESENTATION_BARRIER).is_err());
        assert!(channel
            .target_backend_session_id_for(PRESENTATION_BARRIER)
            .is_none());

        // A bind from another run is refused.
        write_bind(&bind("qa-run-OTHER", TEST_OPERATION_ID, "backend-real-1"));
        assert!(channel.adopt_runner_bind(PRESENTATION_BARRIER).is_err());
        // A wildcard target is refused by the channel's own binding rule.
        write_bind(&bind(TEST_RUN_ID, TEST_OPERATION_ID, "*"));
        assert!(channel.adopt_runner_bind(PRESENTATION_BARRIER).is_err());
        assert!(channel
            .target_backend_session_id_for(PRESENTATION_BARRIER)
            .is_none());

        // The correlated concrete bind is installed and acknowledged.
        write_bind(&bind(TEST_RUN_ID, TEST_OPERATION_ID, "backend-real-1"));
        assert_eq!(
            channel.adopt_runner_bind(PRESENTATION_BARRIER).unwrap(),
            "backend-real-1"
        );
        assert_eq!(
            channel
                .target_backend_session_id_for(PRESENTATION_BARRIER)
                .as_deref(),
            Some("backend-real-1")
        );
        let ack: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("{PRESENTATION_BARRIER}.bound-ack.json")))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ack["targetBackendSessionId"], json!("backend-real-1"));
        assert_eq!(ack["runId"], json!(TEST_RUN_ID));

        // A later conflicting bind is refused: an installed target is never
        // redirected by a control file.
        write_bind(&bind(TEST_RUN_ID, TEST_OPERATION_ID, "backend-other"));
        assert!(channel.adopt_runner_bind(PRESENTATION_BARRIER).is_err());
        assert_eq!(
            channel
                .target_backend_session_id_for(PRESENTATION_BARRIER)
                .as_deref(),
            Some("backend-real-1")
        );
    }

    // The daemon facts: an unobserved field must stay unobserved (the classifier

    // parseable because they are reported (with their hook), never invented.
    #[test]
    fn fixture_kind_requests_are_parsed_and_unknown_names_refused() {
        assert!(parse_fixture_kinds(None).unwrap().is_empty());
        assert!(parse_fixture_kinds(Some("   ")).unwrap().is_empty());
        assert_eq!(
            parse_fixture_kinds(Some(" source , created ,idle ")).unwrap(),
            vec![
                QaFixtureKind::Source,
                QaFixtureKind::Created,
                QaFixtureKind::Idle
            ]
        );
        assert_eq!(
            parse_fixture_kinds(Some("idle,idle")).unwrap(),
            vec![QaFixtureKind::Idle]
        );
        assert_eq!(
            parse_fixture_kinds(Some("adopted,externally-stopped")).unwrap(),
            vec![QaFixtureKind::Adopted, QaFixtureKind::ExternallyStopped]
        );
        let error = parse_fixture_kinds(Some("source,bogus")).unwrap_err();
        assert!(
            error.contains("bogus"),
            "the unknown kind must be named: {error}"
        );
    }

    // Only the kinds with a real product path are constructible here; the one that
    // is not must report its own hook, never a session this lane cannot attest.
    #[test]
    fn unconstructible_fixture_kinds_report_a_hook_instead_of_a_session() {
        assert_eq!(
            QaFixtureKind::Source.creation(),
            FixtureCreation::PlainSpawn
        );
        assert_eq!(QaFixtureKind::Idle.creation(), FixtureCreation::PlainSpawn);
        // `created` is the only kind with local-split-create provenance.
        assert_eq!(
            QaFixtureKind::Created.creation(),
            FixtureCreation::LocalSplit
        );
        // `externally-stopped` is constructible: a plain spawn whose process is then
        // really stopped through the PTY signal path, which never touches the
        // suspension ownership ledger and so is honestly unowned.
        assert_eq!(
            QaFixtureKind::ExternallyStopped.creation(),
            FixtureCreation::StoppedPlainSpawn
        );

        let mut hooks = Vec::new();
        for kind in [QaFixtureKind::Adopted, QaFixtureKind::DaemonListenerStall] {
            match kind.creation() {
                FixtureCreation::Unsupported(hook) => hooks.push(hook),
                other => panic!("{} must not be constructible: {other:?}", kind.as_str()),
            }
        }
        assert!(hooks.iter().all(|hook| !hook.is_empty()));
        assert_ne!(
            hooks[0], hooks[1],
            "each unsupported kind names its own hook"
        );
    }

    // The kind claims: an observation the daemon really reported outranks an
    // intended kind, an intention the daemon's reply does not support is refused

    // The settlement carries the construction audit, so a kind that could not be
    // built is visible in the receipt instead of being silently absent.
    #[test]
    fn fixture_settlement_carries_the_creation_audit() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        let channel = QaBarrierChannel::from_env_values(
            dir.to_str().unwrap(),
            TEST_RUN_ID,
            Some(TEST_OPERATION_ID),
        )
        .unwrap();

        let inventory = GuiFixtureInventory::from_sessions(vec![QaFixtureSession {
            backend_session_id: "pty-real-1".to_string(),
            kind: "source".to_string(),
            stop_probe_state: None,
            ownership_receipt: json!({
                "backendSessionId": "pty-real-1",
                "fixtureKindBasis": "daemon-reports-running",
                "qaCreated": true,
            }),
        }]);
        let creation = GuiFixtureCreation {
            requested: vec![QaFixtureKind::Source, QaFixtureKind::Adopted],
            assignments: vec![("pty-real-1".to_string(), QaFixtureKind::Source)],
            unsupported: vec![(QaFixtureKind::Adopted, "needs a real retained handover")],
            failures: vec!["created: local split create failed: timeout".to_string()],
            elapsed_ms: 412,
        };

        assert!(channel.emit_fixture_setup_from_sessions(&inventory, &creation));
        let lines = read_lines(&dir, "fixture-setup");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["sessionId"], json!("pty-real-1"));
        assert_eq!(
            lines[0]["fixtureKindsRequested"],
            json!(["source", "adopted"])
        );
        assert_eq!(lines[0]["fixtureKindsClaimed"], json!(["source"]));
        assert_eq!(
            lines[0]["fixtureKindsUnsupported"][0]["kind"],
            json!("adopted")
        );
        assert_eq!(
            lines[0]["fixtureKindsUnsupported"][0]["hook"],
            json!("needs a real retained handover")
        );
        assert_eq!(
            lines[0]["fixtureCreationFailures"],
            json!(["created: local split create failed: timeout"])
        );
        assert_eq!(lines[0]["fixtureCreationElapsedMs"], json!(412));
        assert_eq!(
            lines[0]["sessions"][0]["ownershipReceipt"]["fixtureKindBasis"],
            json!("daemon-reports-running")
        );

        // Without a correlation identity the settlement is refused instead of
        // written uncorrelatable.
        let uncorrelated = QaBarrierChannel::new(dir.clone(), TEST_RUN_ID.to_string());
        assert!(!uncorrelated.emit_fixture_setup_from_sessions(&inventory, &creation));
        assert_eq!(read_lines(&dir, "fixture-setup").len(), 1);
    }

}
