//! Private QA liveness producers owned by the terminal (daemon) layer.
//!
//! Runner contract (`scripts/qa/pane-liveness.mjs` `SCENARIO_PLANS`):
//!
//! - `marker-output` — the terminal layer owns this receipt, its fields and its
//!   line indices. `output`/`outputSequence` come from the session's real output
//!   hub, `ptyCreatedCount` from the real local-PTY accounting of this process,
//!   and `frameSubmitted` from the native lane's real frame-submission sidecar
//!   ([`FRAME_SUBMITTED_FILE`], written by `native_terminal/surface_host.rs`
//!   with the hub sequence each submitted frame really covers). A marker receipt
//!   is settled only once that evidence reaches the occurrence's own sequence;
//!   the negative is reported truthfully, never upgraded.
//! - `suspension-receipt` — settled only after a successful identity-verified OS
//!   actuation, carrying the ownership classification of a Ferryx-owned stop
//!   (actuated, then auto-resumed on the same process) and of an external stop
//!   (observed, never claimed, never auto-resumed).
//! - `eof-handled` — the runner's `exercise-eof` control ends ONE output stream
//!   this lane owns. The stream is a real local PTY spawned through the
//!   production service path (never the runner's own pane), subscribed through
//!   the production attach path before it ends, and ended by letting its shell
//!   exit, so the PTY reader reaches its real end of file. The receipt is settled
//!   from what the product really did next: the output pump finishing (the
//!   daemon's own end-of-stream signal), the hub's EOF path closing that
//!   subscription, the lifecycle watcher finalizing the natural exit, and this
//!   daemon's own PTY accounting proving no replacement PTY was created. A
//!   stream whose end cannot be observed settles nothing.
//!
//! Gating: the whole module is compiled only with `local-split-qa` +
//! `native-terminal`, and every producer additionally requires the private
//! channel the runner installed from `FERRYX_QA_BARRIER_DIR` / `FERRYX_QA_RUN_ID`
//! (plus `FERRYX_QA_OPERATION_ID` for the scenarios that pre-arm no barrier).
//! A normal build has no QA surface at all.
//!
//! Process topology: PTYs, their output hub and the suspension ledger live in
//! the daemon process, while native frames are submitted by the GUI process.
//! [`start`] installs the channel for the daemon process (the GUI installs its
//! own from the same inherited env), so both halves of the marker receipt meet
//! in the shared channel directory.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use super::service::auto_resume_suspension;
use super::suspension::{classify_stop_source, resume_owned, SuspensionSource, SuspensionTarget};
use super::{PtySession, TerminalService};
use ferryx_foundation::qa_barrier::{self, write_json_atomic, QaBarrierChannel};
use ferryx_terminal::qa_liveness::owned_process_identity;
pub(crate) use ferryx_terminal::qa_liveness::OwnedProcessIdentity;

pub(crate) const MARKER_OUTPUT_RECEIPT: &str = "marker-output";
/// Receipt the runner awaits for the suspension ownership classification.
pub(crate) const SUSPENSION_RECEIPT: &str = "suspension-receipt";
/// Runner->product control that triggers the suspension ownership check.
pub const SUSPENSION_CHECK_COMMAND: &str = "trigger-suspension-check";
/// Receipt the runner awaits for the real EOF handling of an owned stream.
pub const EOF_HANDLED_RECEIPT: &str = "eof-handled";
/// Runner->product control that ends one QA-owned output stream. The runner
/// issues it after the classifier stages and asserts two things about the
/// settlement: the product really observed the EOF (`eofObserved`) and the EOF
/// handling created no replacement PTY (`newPtyCreated`).
pub const EXERCISE_EOF_COMMAND: &str = "exercise-eof";
/// The only action this consumer implements. Anything else is reported as
/// unsettled instead of being half-honored.
pub const EOF_ACTION_END_OUTPUT_STREAM: &str = "end-output-stream";
/// The terminal's own end-of-stream gesture: an interactive shell exits on
/// `exit`, which ends the PTY's output stream at its real end of file.
///
/// The line terminator is platform-specific. Windows ConPTY delivers Enter as CARRIAGE RETURN,
/// so a bare `\n` never completes the line there.
#[cfg(windows)]
const EOF_EXIT_INPUT: &[u8] = b"exit\r\n";
#[cfg(not(windows))]
const EOF_EXIT_INPUT: &[u8] = b"exit\n";
/// Bound on answering the QA-owned shell's own startup VT queries before ending its stream.
///
/// A freshly spawned shell sends its startup queries before its first prompt and BLOCKS until
/// they are answered. A production pane is answered by the app's native surface host, which
/// knows the session is starting up; this lane runs in the DAEMON, where no surface host exists,
/// so it must answer them itself. Measured without this: the shell's ONLY published bytes were
/// the 4-byte `ESC[6n`, with no prompt at all.
const EOF_STARTUP_QUERY_WINDOW_MS: u64 = 1_200;
const EOF_COLS: u16 = 80;
const EOF_ROWS: u16 = 24;
/// Bound on the private control watch for `exercise-eof`. The runner issues it
/// inside the native scenario, well after this daemon boots, so the window
/// covers the whole scenario while still stopping a stray watcher.
const EXERCISE_EOF_WINDOW_MS: u64 = 300_000;
/// Bounded wait for the stream's own end. The runner's budget for this step is
/// `BUDGETS.stageAttachListenerMs` (4s), so the settlement stays well inside it:
/// the shell's exit ends the stream, the hub close that follows is immediate,
/// and only a slow shell startup can approach this bound.
const EOF_STREAM_END_WINDOW_MS: u64 = 2_500;
/// Bounded wait for the hub's EOF path once the output pump has finished. The
/// pump removes the session hub before its own end-of-stream signal fires, so
/// this only bounds the pathological case.
const EOF_HUB_CLOSE_WINDOW_MS: u64 = 250;
/// Bounded settle of the lifecycle watcher's registry cleanup. It is evidence,
/// not the pass criterion (which is gated on the two real EOF observations), so
/// a slow cleanup is reported truthfully instead of being waited out. The
/// watcher removes the session in the same iteration that ends the pump, so this
/// only covers scheduling.
const EOF_REGISTRY_SETTLE_WINDOW_MS: u64 = 250;
/// Registry settle cadence: the private channel's own control cadence.
const EOF_REGISTRY_TICK_MS: u64 = 25;
pub const EOF_PRODUCER: &str = "terminal-qa-eof";
/// Shared sidecar of the cross-lane frame-evidence contract: the native lane is
/// its only writer, one correlated JSON object per real frame submission.
pub const FRAME_SUBMITTED_FILE: &str = "frame-submitted.jsonl";
/// Matches `QA_MARKER_SENTINEL` in `native_terminal/surface_host.rs` and
/// `MARKER_TEXT` in `scripts/lib/qa-scenarios/native-driver.mjs`.
pub const MARKER_TEXT: &str = "FERRYX_SPLIT_READY";
const OUTPUT_TAIL_LIMIT: usize = 8 * 1024;
/// The runner's presentation stage budget: a frame not submitted within it is
/// not presentation evidence, so the marker receipt settles with the truthful
/// negative instead of waiting past the runner's own bound.
const FRAME_SUBMISSION_WINDOW_MS: u64 = 2_000;
/// Matches `RELEASE_POLL_MS` in `ipc/qa_barrier.rs`: the private channel's own
/// control-watch cadence.
const CONTROL_POLL_MS: u64 = 25;
/// Bound on the private control watch for `trigger-suspension-check`; the
/// runner triggers it right after `fixture-setup`, so this only stops a stray
/// watcher from living forever.
const SUSPENSION_CHECK_WINDOW_MS: u64 = 60_000;
/// The observer never blocks or grows the PTY output pump: a saturated queue
/// drops observations, so a missing receipt stays a truthful failure.
const QA_EVENT_QUEUE: usize = 1024;
const MARKER_PRODUCER: &str = "terminal-qa-liveness";
const SUSPENSION_PRODUCER: &str = "terminal-qa-suspension";
pub const LOCAL_OWNER_COMPONENT: &str = "terminal-local-pty";
const LOCAL_OWNER_PACKET_FILE: &str = "local-pty-owner-audit.json";

#[derive(Clone)]
pub struct LocalOwnerAudit {
    pub audit_id: String,
    pub owner_id: String,
    pub owner: Value,
    pub baseline_seq: u64,
    pub next_seq: u64,
    pub requests: Vec<Value>,
    pub deliveries: Vec<Value>,
    pub pending: BTreeMap<String, OwnedProcessIdentity>,
    pub closed: bool,
    pub consumed_controls: HashSet<String>,
    pub control_acks: HashMap<String, String>,
    pub next_command_seq: u64,
}

static LOCAL_OWNER_AUDIT: OnceLock<Mutex<Option<LocalOwnerAudit>>> = OnceLock::new();
static LOCAL_OWNER_CONTROL: OnceLock<Mutex<Option<LocalOwnerControl>>> = OnceLock::new();
static LOCAL_OWNER_COMPLETE: OnceLock<Mutex<Option<Value>>> = OnceLock::new();

struct LocalOwnerControl {
    stop: std_mpsc::Sender<()>,
    worker: JoinHandle<()>,
}

fn write_control_ack_values(
    dir: &Path,
    command: &str,
    command_id: &str,
    run_id: &str,
    operation_id: &str,
    accepted: bool,
    packet_file: Option<&str>,
) -> Result<(), String> {
    let mut ack = json!({"commandId": command_id, "runId": run_id,
        "operationId": operation_id, "accepted": accepted});
    if let Some(file) = packet_file {
        ack["packetFile"] = json!(file);
    }
    let path = dir.join(format!("{command}.ack.{command_id}.json"));
    write_json_atomic(
        dir,
        path.file_name()
            .and_then(|name| name.to_str())
            .ok_or("invalid ack name")?,
        &ack,
    )
    .map_err(|error| error.to_string())
}

pub fn valid_local_owner_command_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub fn local_owner_identity_ack(request: &Value, owner: Option<LocalOwnerIdentity>) -> Value {
    json!({"commandId":request["commandId"], "commandSeq":request["commandSeq"],
        "runId":request["runId"], "operationId":request["operationId"],
        "accepted":owner.is_some(), "owner":owner})
}

fn local_owner_audit() -> &'static Mutex<Option<LocalOwnerAudit>> {
    LOCAL_OWNER_AUDIT.get_or_init(|| Mutex::new(None))
}

fn process_local_owner_audit_controls(
    channel: &QaBarrierChannel,
    controls: Vec<(&'static str, &'static str, Value)>,
) {
    let Some(operation) = channel.operation_id() else {
        return;
    };
    let Some(dir) = barrier_dir() else {
        return;
    };
    for (command, action, request) in controls {
        let command_id = request["commandId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if action == "identity" {
            let owner = local_owner_audit_identity(channel.run_id());
            let ack = local_owner_identity_ack(&request, owner);
            let file = format!("{command}.ack.{command_id}.json");
            let _ = write_json_atomic(&dir, &file, &ack);
            continue;
        }
        let Ok(mut state) = local_owner_audit().lock() else {
            continue;
        };
        if state
            .as_ref()
            .is_some_and(|audit| audit.consumed_controls.contains(&command_id))
        {
            let _ = write_control_ack_values(
                &dir,
                command,
                &command_id,
                channel.run_id(),
                &operation,
                true,
                None,
            );
            continue;
        }
        let command_seq = request["commandSeq"].as_u64().unwrap_or_default();
        if action == "open"
            && state
                .as_ref()
                .is_some_and(|audit| audit.audit_id != request["auditId"])
        {
            let _ = write_control_ack_values(
                &dir,
                command,
                &command_id,
                channel.run_id(),
                &operation,
                false,
                None,
            );
            continue;
        }
        if action == "open"
            && state
                .as_ref()
                .is_some_and(|audit| audit.audit_id == request["auditId"])
        {
            if let Some(audit) = state.as_mut() {
                if audit.accept_control(&command_id, command_seq) {
                    audit.consumed_controls.insert(command_id.clone());
                    drop(state);
                    let _ = write_control_ack_values(
                        &dir,
                        command,
                        &command_id,
                        channel.run_id(),
                        &operation,
                        true,
                        None,
                    );
                    continue;
                }
            }
            let _ = write_control_ack_values(
                &dir,
                command,
                &command_id,
                channel.run_id(),
                &operation,
                false,
                None,
            );
            continue;
        }
        if action != "open"
            && state
                .as_ref()
                .is_none_or(|audit| audit.audit_id != request["auditId"])
        {
            let _ = write_control_ack_values(
                &dir,
                command,
                &command_id,
                channel.run_id(),
                &operation,
                false,
                None,
            );
            continue;
        }
        if let Some(audit) = state.as_mut() {
            if !audit.accept_control(&command_id, command_seq) {
                let _ = write_control_ack_values(
                    &dir,
                    command,
                    &command_id,
                    channel.run_id(),
                    &operation,
                    false,
                    None,
                );
                continue;
            }
            audit.consumed_controls.insert(command_id.clone());
        } else if action == "open" && command_seq != 1 {
            let _ = write_control_ack_values(
                &dir,
                command,
                &command_id,
                channel.run_id(),
                &operation,
                false,
                None,
            );
            continue;
        }
        drop(state);
        let audit_id = request["auditId"].as_str().unwrap_or_default().to_string();
        match action {
            "open" => {
                if let Ok(completed) = LOCAL_OWNER_COMPLETE.get_or_init(|| Mutex::new(None)).lock()
                {
                    if completed
                        .as_ref()
                        .is_some_and(|packet| packet["auditId"] == audit_id)
                    {
                        let _ = write_control_ack_values(
                            &dir,
                            command,
                            &command_id,
                            channel.run_id(),
                            &operation,
                            true,
                            None,
                        );
                        continue;
                    }
                }
                let Some(owner) = local_owner_audit_identity(channel.run_id()) else {
                    let _ = write_control_ack_values(
                        &dir,
                        command,
                        &command_id,
                        channel.run_id(),
                        &operation,
                        false,
                        None,
                    );
                    continue;
                };
                let Ok(mut state) = local_owner_audit().lock() else {
                    continue;
                };
                if state
                    .as_ref()
                    .is_some_and(|audit| audit.audit_id == audit_id)
                {
                    if let Some(audit) = state.as_mut() {
                        audit.consumed_controls.insert(command_id.clone());
                    }
                    drop(state);
                    let _ = write_control_ack_values(
                        &dir,
                        command,
                        &command_id,
                        channel.run_id(),
                        &operation,
                        true,
                        None,
                    );
                    continue;
                }
                if state.is_some() {
                    continue;
                }
                let mut audit = LocalOwnerAudit {
                    audit_id: audit_id.clone(),
                    owner_id: owner.owner_id.clone(),
                    owner: serde_json::to_value(&owner).unwrap_or(Value::Null),
                    baseline_seq: 0,
                    next_seq: 0,
                    requests: Vec::new(),
                    deliveries: Vec::new(),
                    pending: BTreeMap::new(),
                    closed: false,
                    consumed_controls: HashSet::new(),
                    control_acks: HashMap::new(),
                    next_command_seq: 2,
                };
                audit
                    .control_acks
                    .insert(command_id.clone(), command_seq.to_string());
                audit.next_command_seq = command_seq + 1;
                audit.consumed_controls.insert(command_id.clone());
                *state = Some(audit);
                drop(state);
                let _ = write_control_ack_values(
                    &dir,
                    command,
                    &command_id,
                    channel.run_id(),
                    &operation,
                    true,
                    None,
                );
            }
            "read" | "close" => {
                let packet = {
                    let Ok(mut state) = local_owner_audit().lock() else {
                        continue;
                    };
                    let Some(audit) = state.as_mut().filter(|audit| audit.audit_id == audit_id)
                    else {
                        continue;
                    };
                    if audit.closed {
                        continue;
                    }
                    audit.next_command_seq = command_seq + 1;
                    if action == "read" {
                        Some(audit.packet(false, channel.run_id(), &operation))
                    } else {
                        let packet =
                            audit.packet(audit.pending.is_empty(), channel.run_id(), &operation);
                        if packet["complete"].as_bool() == Some(true) {
                            audit.closed = true;
                        }
                        Some(packet)
                    }
                };
                if let Some(packet) = packet {
                    let file = if action == "read" {
                        "local-pty-owner-read.receipt.json"
                    } else {
                        LOCAL_OWNER_PACKET_FILE
                    };
                    let packet_path = dir.join(file);
                    let ack_path = dir.join(format!("{command}.ack.{command_id}.json"));
                    let packet_copy = packet.clone();
                    let command_id_copy = command_id.clone();
                    let run_id = channel.run_id().to_string();
                    let operation_copy = operation.clone();
                    let file_copy = file.to_string();
                    let packet_result = write_json_atomic(
                        packet_path.parent().unwrap_or(Path::new(".")),
                        &file_copy,
                        &packet_copy,
                    );
                    let ack_result = packet_result
                        .as_ref()
                        .map_err(|error| error.to_string())
                        .and_then(|_| {
                            write_control_ack_values(
                                ack_path.parent().unwrap_or(Path::new(".")),
                                command,
                                &command_id_copy,
                                &run_id,
                                &operation_copy,
                                true,
                                Some(&file_copy),
                            )
                        });
                    if ack_result.is_ok()
                        && action == "close"
                        && packet["complete"].as_bool() == Some(true)
                    {
                        if let Ok(mut completed) =
                            LOCAL_OWNER_COMPLETE.get_or_init(|| Mutex::new(None)).lock()
                        {
                            *completed = Some(packet);
                        }
                    }
                    if ack_result.is_err() {
                        if let Ok(mut state) = local_owner_audit().lock() {
                            if let Some(audit) =
                                state.as_mut().filter(|audit| audit.audit_id == audit_id)
                            {
                                audit.closed = false;
                                audit.control_acks.remove(&command_id);
                                audit.consumed_controls.remove(&command_id);
                                audit.next_command_seq = command_seq;
                            }
                        }
                    }
                }
            }
            _ => unreachable!(),
        }
    }
}

fn start_local_owner_control(channel: Arc<QaBarrierChannel>) {
    let slot = LOCAL_OWNER_CONTROL.get_or_init(|| Mutex::new(None));
    let Ok(mut slot) = slot.lock() else {
        return;
    };
    if slot.is_some() {
        return;
    }
    let (stop, stopped) = std_mpsc::channel();
    let worker = thread::Builder::new()
        .name("ferryx-qa-local-owner-control".into())
        .spawn(move || {
            let Some(dir) = barrier_dir() else {
                return;
            };
            let Some(operation) = channel.operation_id() else {
                return;
            };
            let mut claim_seq = 0_u64;
            loop {
                if stopped.try_recv().is_ok() {
                    break;
                }
                let commands = [
                    ("local-pty-owner-identity", "identity"),
                    ("local-pty-owner-open", "open"),
                    ("local-pty-owner-read", "read"),
                    ("local-pty-owner-close", "close"),
                ];
                let mut ready = Vec::new();
                for (command, action) in commands {
                    let path = dir.join(format!("{command}.request.json"));
                    claim_seq += 1;
                    let request_claimed = dir.join(format!(
                        "{command}.processing.{}.{claim_seq}.json",
                        std::process::id()
                    ));
                    if std::fs::rename(&path, &request_claimed).is_err() {
                        continue;
                    }
                    let claimed = request_claimed;
                    let Ok(metadata) = std::fs::symlink_metadata(&claimed) else {
                        let _ = std::fs::remove_file(&claimed);
                        continue;
                    };
                    if !metadata.file_type().is_file() {
                        let _ = std::fs::remove_file(&claimed);
                        continue;
                    }
                    let Ok(text) = std::fs::read_to_string(&claimed) else {
                        let _ = std::fs::remove_file(&claimed);
                        continue;
                    };
                    let Ok(request) = serde_json::from_str::<Value>(&text) else {
                        let _ = std::fs::remove_file(&claimed);
                        continue;
                    };
                    let command_id = request
                        .get("commandId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !valid_local_owner_command_id(command_id) {
                        let _ = std::fs::remove_file(&claimed);
                        continue;
                    }
                    let consumed = dir.join(format!("{command}.consumed.{command_id}"));
                    if std::fs::rename(&claimed, &consumed).is_err() {
                        continue;
                    }
                    if request.get("runId").and_then(Value::as_str) != Some(channel.run_id())
                        || request.get("operationId").and_then(Value::as_str)
                            != Some(operation.as_str())
                        || (action != "identity"
                            && request
                                .get("auditId")
                                .and_then(Value::as_str)
                                .is_none_or(str::is_empty))
                        || request.get("commandSeq").and_then(Value::as_u64).is_none()
                    {
                        let _ = write_control_ack_values(
                            &dir,
                            command,
                            command_id,
                            channel.run_id(),
                            &operation,
                            false,
                            None,
                        );
                        let _ = std::fs::remove_file(consumed);
                        continue;
                    }
                    ready.push((command, action, request));
                }
                ready.sort_by_key(|(_, _, request)| {
                    request["commandSeq"].as_u64().unwrap_or(u64::MAX)
                });
                process_local_owner_audit_controls(&channel, ready);
                match stopped.recv_timeout(Duration::from_millis(CONTROL_POLL_MS)) {
                    Ok(()) | Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        });
    if let Ok(worker) = worker {
        *slot = Some(LocalOwnerControl { stop, worker });
    }
}

pub(crate) fn stop_local_owner_control() {
    let slot = LOCAL_OWNER_CONTROL.get_or_init(|| Mutex::new(None));
    let Ok(mut slot) = slot.lock() else {
        return;
    };
    if let Some(control) = slot.take() {
        let _ = control.stop.send(());
        let _ = control.worker.join();
    }
}

pub(crate) fn ensure_local_owner_control() {
    let Some(channel) = qa_barrier::active_channel() else {
        return;
    };
    start_local_owner_control(channel);
}

pub(crate) fn record_local_pty_event(
    session: &PtySession,
    operation: &str,
    kind: &str,
    payload: Value,
    identity: Option<OwnedProcessIdentity>,
    result: Result<(), String>,
) -> Option<String> {
    ensure_local_owner_control();
    let Ok(mut state) = local_owner_audit().lock() else {
        return None;
    };
    let Some(audit) = state.as_mut() else {
        return None;
    };
    if audit.closed {
        return None;
    }
    audit.record_lifecycle(
        session.id(),
        session.incarnation()?,
        operation,
        kind,
        payload,
        identity,
        result,
    )
}

impl LocalOwnerAudit {
    pub fn record_lifecycle(
        &mut self,
        session_id: &str,
        incarnation: &str,
        operation: &str,
        kind: &str,
        payload: Value,
        identity: Option<OwnedProcessIdentity>,
        result: Result<(), String>,
    ) -> Option<String> {
        let audit = self;
        if audit.closed {
            return None;
        }
        let prefix = identity
            .as_ref()
            .map(|identity| format!("{}:{}:{}:", session_id, identity.incarnation, operation));
        let mutation_id = if kind == "delivery" {
            payload
                .get("mutationId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|id| id.starts_with(&format!("{session_id}:{incarnation}:{operation}:")))
                .filter(|id| {
                    audit.pending.contains_key(id)
                        || (operation == "create"
                            && audit
                                .requests
                                .iter()
                                .any(|row| row["mutationId"].as_str() == Some(id.as_str())))
                })
        } else {
            prefix.map(|prefix| format!("{prefix}{:020}", audit.next_seq + 1))
        };
        if kind == "request" {
            if let (Some(id), Some(identity)) = (&mutation_id, identity.as_ref()) {
                audit.pending.insert(id.clone(), identity.clone());
            }
        }
        if kind == "delivery" && operation == "create" {
            if let (Some(id), Some(identity)) = (&mutation_id, identity.as_ref()) {
                audit.pending.insert(id.clone(), identity.clone());
            }
        }
        if kind == "request" && identity.is_none() {
            let mut event = json!({"sessionId": session_id, "incarnation": incarnation,
            "runId": audit_run_id(), "operationId": audit_operation_id(), "payload": payload,
            "error": "owned process identity unavailable", "pid":null, "executable":null, "processStart":null});
            event["typedResult"] = json!("identity-unavailable");
            audit.record(
                kind,
                operation,
                mutation_id.clone().map(Value::String),
                event,
            );
            return None;
        }
        let captured_identity = mutation_id.as_ref().and_then(|id| audit.pending.get(id));
        let mut event = json!({"sessionId": session_id, "incarnation": incarnation,
        "pid": captured_identity.map(|child| child.pid), "executable": captured_identity.map(|child| child.executable.as_str()),
        "processStart": captured_identity.map(|child| child.process_start.as_str()), "runId": audit_run_id(),
        "operationId": audit_operation_id(), "payload": payload});
        event["mutationId"] = json!(mutation_id);
        if kind == "delivery" {
            if result.is_ok() && captured_identity.is_some() && mutation_id.is_some() {
                audit.record(
                    kind,
                    operation,
                    mutation_id.clone().map(Value::String),
                    event,
                );
                if let Some(id) = mutation_id.as_ref() {
                    audit.pending.remove(id);
                }
            }
        } else {
            if let Err(error) = result {
                event["error"] = json!(error);
            }
            audit.record(
                kind,
                operation,
                mutation_id.clone().map(Value::String),
                event,
            );
        }
        mutation_id
    }
}

pub(crate) fn record_local_pty_missing_session(
    session_id: &str,
    operation: &str,
    result: Result<(), String>,
) {
    let Ok(mut state) = local_owner_audit().lock() else {
        return;
    };
    let Some(audit) = state.as_mut() else {
        return;
    };
    if audit.closed {
        return;
    }
    let mut event = json!({"sessionId": session_id, "runId": audit_run_id(),
        "operationId": audit_operation_id(), "typedResult": "session-not-found",
        "pid": null, "executable": null, "processStart": null});
    if let Err(error) = result {
        event["error"] = json!(error);
    }
    audit.record("request", operation, None, event);
}

pub(crate) fn record_local_pty_create_request(
    session_id: &str,
    incarnation: &str,
) -> Option<String> {
    ensure_local_owner_control();
    let Ok(mut state) = local_owner_audit().lock() else {
        return None;
    };
    let audit = state.as_mut()?;
    audit.record_create_request(session_id, incarnation)
}

impl LocalOwnerAudit {
    pub fn record_create_request(&mut self, session_id: &str, incarnation: &str) -> Option<String> {
        let audit = self;
        if audit.closed {
            return None;
        }
        let token = format!(
            "{session_id}:{incarnation}:create:{:020}",
            audit.next_seq + 1
        );
        audit.record(
            "request",
            "create",
            Some(json!(token)),
            json!({"sessionId":session_id,
        "incarnation":incarnation, "pid":null, "executable":null, "processStart":null,
        "typedResult":"not-yet-spawned"}),
        );
        Some(token)
    }
}

fn audit_run_id() -> Option<String> {
    std::env::var("FERRYX_QA_RUN_ID").ok()
}

fn audit_operation_id() -> Option<String> {
    std::env::var(ferryx_foundation::qa_barrier::OPERATION_ID_ENV).ok()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalOwnerIdentity {
    pub owner_id: String,
    pub pid: u32,
    pub executable: String,
    pub process_start: String,
    pub component: String,
}

pub(crate) fn local_owner_audit_identity(run_id: &str) -> Option<LocalOwnerIdentity> {
    if audit_run_id().as_deref() != Some(run_id) {
        return None;
    }
    let process = owned_process_identity::capture(std::process::id()).ok()?;
    let executable = std::env::current_exe().ok()?.to_string_lossy().into_owned();
    Some(LocalOwnerIdentity {
        owner_id: format!("{LOCAL_OWNER_COMPONENT}:{run_id}:{}", std::process::id()),
        pid: std::process::id(),
        executable,
        process_start: process.process_start,
        component: LOCAL_OWNER_COMPONENT.into(),
    })
}

impl LocalOwnerAudit {
    pub fn accept_control(&mut self, command_id: &str, command_seq: u64) -> bool {
        if self.control_acks.contains_key(command_id)
            || self.closed
            || command_seq != self.next_command_seq
        {
            return false;
        }
        self.control_acks
            .insert(command_id.to_string(), command_seq.to_string());
        self.next_command_seq = command_seq + 1;
        self.consumed_controls.insert(command_id.to_string())
    }

    pub fn record(
        &mut self,
        kind: &str,
        operation: &str,
        mutation_id: Option<Value>,
        payload: Value,
    ) {
        self.next_seq += 1;
        let mut row = json!({"kind": kind, "ownerId": self.owner_id, "pid": self.owner["pid"],
            "executable": self.owner["executable"], "processStart": self.owner["processStart"],
            "seq": self.next_seq, "operation": operation, "payload": payload});
        row["runId"] = json!(audit_run_id());
        row["operationId"] = json!(audit_operation_id());
        if let Some(mutation_id) = mutation_id {
            row["mutationId"] = mutation_id;
        }
        if let Some(session_id) = row.get("payload").and_then(|p| p.get("sessionId")).cloned() {
            row["sessionId"] = session_id;
        }
        if let Some(incarnation) = row
            .get("payload")
            .and_then(|p| p.get("incarnation"))
            .cloned()
        {
            row["incarnation"] = incarnation;
        }
        for field in ["runId", "operationId"] {
            if let Some(value) = row.get("payload").and_then(|p| p.get(field)).cloned() {
                row[field] = value;
            }
        }
        if kind == "request" {
            self.requests.push(row);
        } else {
            self.deliveries.push(row);
        }
    }

    pub fn packet(&self, complete: bool, run_id: &str, operation_id: &str) -> Value {
        let complete = complete
            && self.requests.iter().all(|request| {
                request.get("mutationId").is_some_and(|token| {
                    self.deliveries
                        .iter()
                        .any(|delivery| delivery.get("mutationId") == Some(token))
                })
            });
        json!({"auditId": self.audit_id, "owner": self.owner, "baselineSeq": self.baseline_seq,
            "endSeq": self.next_seq, "complete": complete, "runId": run_id,
            "operationId": operation_id, "requests": self.requests, "deliveries": self.deliveries})
    }

    #[cfg(feature = "test-support")]
    pub fn pending_mutation_for(
        &self,
        session_id: &str,
        incarnation: &str,
        operation: &str,
    ) -> Option<String> {
        let prefix = format!("{session_id}:{incarnation}:{operation}:");
        let mut matches = self.pending.keys().filter(|key| key.starts_with(&prefix));
        let first = matches.next()?.clone();
        matches.next().is_none().then_some(first)
    }
}

#[derive(Default)]
pub struct OwnedPtyAccounting {
    created_total: AtomicU64,
    per_session: Mutex<HashMap<String, u64>>,
}

impl OwnedPtyAccounting {
    pub fn record_creation(&self, session_id: &str) -> u64 {
        self.created_total.fetch_add(1, Ordering::AcqRel);
        let mut counts = self
            .per_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = counts.entry(session_id.to_string()).or_insert(0);
        *entry += 1;
        *entry
    }

    pub fn creations_for(&self, session_id: &str) -> u64 {
        self.per_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn created_total(&self) -> u64 {
        self.created_total.load(Ordering::Acquire)
    }
}

fn owned_pty_accounting() -> &'static OwnedPtyAccounting {
    static ACCOUNTING: OnceLock<OwnedPtyAccounting> = OnceLock::new();
    ACCOUNTING.get_or_init(OwnedPtyAccounting::default)
}

/// Real creations of local PTYs by this process: per session id and in total.
pub(crate) fn pty_created_counts(session_id: &str) -> (u64, u64) {
    let accounting = owned_pty_accounting();
    (
        accounting.creations_for(session_id),
        accounting.created_total(),
    )
}

/// Called from the successful local spawn path only: an adopted transfer is not
/// a creation, and nothing else may inflate the count.
pub(crate) fn record_owned_pty_creation(session: &Arc<PtySession>) {
    let session_id = session.id();
    owned_pty_accounting().record_creation(session_id);
    let Some(channel) = qa_barrier::active_channel() else {
        return;
    };
    let Some(operation_id) = channel.operation_id() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let session_id = session_id.to_string();
    let owned = session.qa_owned_child();
    let session = Arc::clone(session);
    handle.spawn(ferryx_foundation::task::boxed(async move {
        let result = ferryx_foundation::blocking::run_blocking(move || {
            let capture = owned.as_ref().map_err(Clone::clone).and_then(|owned| {
                if session.incarnation() != Some(owned.incarnation.as_str()) {
                    return Err("session incarnation changed".into());
                }
                owned.capture(|pid| {
                    owned_process_identity::capture(pid)
                        .map(|identity| (identity.executable, identity.process_start))
                        .map_err(|error| error.to_string())
                })
            });
            let mut payload = owned_pty_creation_payload(
                &session_id,
                owned.as_ref().ok().map(|owned| owned.pid),
                owned.as_ref().ok().map(|owned| owned.incarnation.as_str()),
                capture
                    .as_ref()
                    .ok()
                    .map(|(exe, start)| (exe.as_str(), start.as_str())),
            );
            if let Err(reason) = capture {
                payload["ownershipUnavailableReason"] = json!(reason);
            }
            channel.append_receipt("owned-pty-creation", &operation_id, payload);
            Ok(())
        })
        .await;
        if let Err(error) = result {
            eprintln!("FERRYX_QA_PTY_OWNERSHIP_RECEIPT_FAILED: {error}");
        }
    }));
}

pub fn run_exact_pid_probe(pid: u32) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("QA_PID_PROBE_FAILED: {error}");
            return 2;
        }
    };
    match runtime.block_on(ferryx_foundation::blocking::run_blocking(move || {
        owned_process_identity::capture(pid)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })) {
        Ok(identity) => {
            println!(
                "{}",
                json!({"exited": false, "executable": identity.executable, "processStart": identity.process_start})
            );
            0
        }
        Err(error) => {
            eprintln!("QA_PID_PROBE_FAILED: {error}");
            2
        }
    }
}

pub fn owned_pty_creation_payload(
    session_id: &str,
    pid: Option<u32>,
    incarnation: Option<&str>,
    identity: Option<(&str, &str)>,
) -> Value {
    let complete = pid.is_some_and(|pid| pid > 0)
        && incarnation.is_some_and(|value| !value.is_empty())
        && identity.is_some_and(|(executable, start)| !executable.is_empty() && !start.is_empty());
    json!({
        "role": "pty", "backendSessionId": session_id, "pid": pid,
        "incarnation": incarnation,
        "executable": identity.map(|(executable, _)| executable),
        "processStart": identity.map(|(_, start)| start),
        "ownershipComplete": complete,
        "ownershipUnavailableReason": if complete { None } else { Some("exact_child_identity_unavailable") },
        "producerComponent": "terminal-qa-owned-pty-creation",
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerObservation {
    pub session_id: String,
    /// Hub sequence of the chunk whose bytes completed the occurrence.
    pub sequence: u64,
    /// The real observed output up to the end of the occurrence.
    pub output: String,
    pub output_byte_count: usize,
}

#[derive(Default)]
pub struct MarkerTracker {
    tails: HashMap<String, Vec<u8>>,
    submitted: HashMap<String, u64>,
}

impl MarkerTracker {
    /// Feeds one really published output chunk. Returns a new occurrence when
    /// the marker completed inside this chunk (or its chunk-boundary overlap);
    /// an occurrence already reported is never reported twice.
    pub fn observe_output(
        &mut self,
        session_id: &str,
        sequence: u64,
        bytes: &[u8],
    ) -> Option<MarkerObservation> {
        let marker = MARKER_TEXT.as_bytes();
        let overlap = marker.len() - 1;
        let tail = self.tails.entry(session_id.to_string()).or_default();
        let mut from = tail.len().saturating_sub(overlap);
        tail.extend_from_slice(bytes);
        if tail.len() > OUTPUT_TAIL_LIMIT {
            let excess = tail.len() - OUTPUT_TAIL_LIMIT;
            tail.drain(..excess);
            from = from.saturating_sub(excess);
        }
        let search_from = from.min(tail.len());
        let end = tail[search_from..]
            .windows(marker.len())
            .position(|window| window == marker)
            .map(|offset| search_from + offset + marker.len())?;
        Some(MarkerObservation {
            session_id: session_id.to_string(),
            sequence,
            output: String::from_utf8_lossy(&tail[..end]).into_owned(),
            output_byte_count: end,
        })
    }

    pub fn note_frame(&mut self, session_id: &str, covered_sequence: u64) {
        let entry = self.submitted.entry(session_id.to_string()).or_insert(0);
        *entry = (*entry).max(covered_sequence);
    }

    pub fn submitted_covering(&self, session_id: &str, sequence: u64) -> bool {
        self.submitted
            .get(session_id)
            .is_some_and(|covered| *covered >= sequence)
    }

    pub fn submitted_sequence(&self, session_id: &str) -> Option<u64> {
        self.submitted.get(session_id).copied()
    }
}

/// Runner field mapping for the marker receipt: `output`, `frameSubmitted` and
/// `ptyCreatedCount` are the fields the frozen runner asserts on, and
/// `frameSubmitted` is true only for real frame evidence covering this output.
pub fn marker_output_payload(
    observation: &MarkerObservation,
    frame_evidence: Option<u64>,
    pty_created_count: u64,
    pty_created_total: u64,
) -> Value {
    json!({
        "sessionId": observation.session_id,
        "output": observation.output,
        "outputSequence": observation.sequence,
        "outputByteCount": observation.output_byte_count,
        "markerText": MARKER_TEXT,
        "frameSubmitted": frame_evidence.is_some(),
        "frameCoveredSequence": frame_evidence,
        "frameEvidenceSource": FRAME_SUBMITTED_FILE,
        "frameEvidenceWindowMs": FRAME_SUBMISSION_WINDOW_MS,
        "ptyCreatedCount": pty_created_count,
        "ptyCreatedTotal": pty_created_total,
        "producerComponent": MARKER_PRODUCER,
    })
}

struct OutputObservation {
    session_id: String,
    sequence: u64,
    bytes: bytes::Bytes,
}

struct QaLivenessState {
    events: mpsc::Sender<OutputObservation>,
}

static STATE: OnceLock<QaLivenessState> = OnceLock::new();

/// Installs the private channel for this process (idempotent, including the
/// pre-launch arm registration the runner requires) and starts the
/// terminal-layer producers. Called from `TerminalService::new`, which the
/// daemon builds inside its runtime; a normal launch or a test reaches no
/// channel and starts nothing.
/// Gives the PTY core the recorder it reports local PTYs to.
pub(crate) fn install_pty_hooks() {
    static HOOKS: ferryx_terminal::qa_liveness::PtyQaHooks =
        ferryx_terminal::qa_liveness::PtyQaHooks {
            ensure_local_owner_control,
            record_local_pty_create_request,
            record_owned_pty_creation,
            record_local_pty_event,
            record_local_pty_missing_session,
            observe_published_output,
        };
    ferryx_terminal::qa_liveness::install_pty_hooks(&HOOKS);
}

pub(crate) fn start(service: TerminalService) {
    let channel = match qa_barrier::active_channel() {
        Some(channel) => channel,
        None => {
            let Ok(channel) = QaBarrierChannel::from_env() else {
                return;
            };
            qa_barrier::install(channel);
            let Some(channel) = qa_barrier::active_channel() else {
                return;
            };
            let (acked, rejected) = channel.scan_and_ack_arms();
            if !rejected.is_empty() {
                eprintln!("FERRYX_QA_ARM_REJECTED: daemon rejected prelaunch arms: {rejected:?}");
            }
            let _ = acked;
            channel
        }
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (events, receiver) = mpsc::channel(QA_EVENT_QUEUE);
    if STATE.set(QaLivenessState { events }).is_err() {
        return;
    }
    start_local_owner_control(Arc::clone(&channel));
    handle.spawn(ferryx_foundation::task::boxed(observer_loop(
        Arc::clone(&channel),
        receiver,
    )));
    handle.spawn(ferryx_foundation::task::boxed(suspension_check_watch(
        service.clone(),
        Arc::clone(&channel),
    )));
    handle.spawn(ferryx_foundation::task::boxed(exercise_eof_watch(
        service, channel,
    )));
}

/// Real output published to the session hub. Non-blocking by construction: the
/// PTY pump must never wait on the private QA channel.
pub(crate) fn observe_published_output(session_id: &str, sequence: u64, bytes: bytes::Bytes) {
    let Some(state) = STATE.get() else {
        return;
    };
    let _ = state.events.try_send(OutputObservation {
        session_id: session_id.to_string(),
        sequence,
        bytes,
    });
}

fn barrier_dir() -> Option<PathBuf> {
    let dir = std::env::var("FERRYX_QA_BARRIER_DIR").ok()?;
    if dir.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(dir))
}

/// Highest sequence a really submitted frame covered for a session, from the
/// native lane's sidecar; only records correlated to this run/operation and
/// session are honored.
fn read_frame_submission(channel: &QaBarrierChannel, session_id: &str) -> Option<u64> {
    let operation_id = channel.operation_id()?;
    read_frame_submission_in(&barrier_dir()?, session_id, channel.run_id(), &operation_id)
}

pub fn read_frame_submission_in(
    dir: &Path,
    session_id: &str,
    run_id: &str,
    operation_id: &str,
) -> Option<u64> {
    let text = std::fs::read_to_string(dir.join(FRAME_SUBMITTED_FILE)).ok()?;
    let mut highest: Option<u64> = None;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record.get("runId").and_then(Value::as_str) != Some(run_id) {
            continue;
        }
        if record.get("operationId").and_then(Value::as_str) != Some(operation_id) {
            continue;
        }
        if record.get("sessionId").and_then(Value::as_str) != Some(session_id) {
            continue;
        }
        if let Some(covered_sequence) = record.get("coveredSequence").and_then(Value::as_u64) {
            highest =
                Some(highest.map_or(covered_sequence, |seen: u64| seen.max(covered_sequence)));
        }
    }
    highest
}

async fn append_receipt(channel: &Arc<QaBarrierChannel>, name: &str, payload: Value) -> bool {
    let Some(operation_id) = channel.operation_id() else {
        return false;
    };
    let channel = Arc::clone(channel);
    let name = name.to_string();
    // The channel's append is synchronous file I/O, so it stays off the
    // runtime thread exactly like the native presentation producer does.
    ferryx_foundation::task::spawn_blocking(move || {
        channel.append_receipt(&name, &operation_id, payload)
    })
    .await
    .is_ok()
}

async fn observer_loop(
    channel: Arc<QaBarrierChannel>,
    mut events: mpsc::Receiver<OutputObservation>,
) {
    let mut tracker = MarkerTracker::default();
    let mut queue: VecDeque<MarkerObservation> = VecDeque::new();
    loop {
        while queue.is_empty() {
            let Some(observation) = events.recv().await else {
                return;
            };
            record_observation(&mut tracker, &mut queue, observation);
        }
        let observation = queue.pop_front().expect("queue was just checked");
        let frame_evidence = await_frame_evidence(
            &channel,
            &mut tracker,
            &mut events,
            &mut queue,
            &observation,
        )
        .await;
        let (pty_created_count, pty_created_total) = pty_created_counts(&observation.session_id);
        let payload = marker_output_payload(
            &observation,
            frame_evidence,
            pty_created_count,
            pty_created_total,
        );
        let _ = append_receipt(&channel, MARKER_OUTPUT_RECEIPT, payload).await;
    }
}

fn record_observation(
    tracker: &mut MarkerTracker,
    queue: &mut VecDeque<MarkerObservation>,
    observation: OutputObservation,
) {
    if let Some(occurrence) = tracker.observe_output(
        &observation.session_id,
        observation.sequence,
        &observation.bytes,
    ) {
        queue.push_back(occurrence);
    }
}

/// Bounded wait for the native lane's real frame evidence covering the
/// occurrence: `Some(covered)` only when a submitted frame really covers it.
async fn await_frame_evidence(
    channel: &Arc<QaBarrierChannel>,
    tracker: &mut MarkerTracker,
    events: &mut mpsc::Receiver<OutputObservation>,
    queue: &mut VecDeque<MarkerObservation>,
    observation: &MarkerObservation,
) -> Option<u64> {
    if tracker.submitted_covering(&observation.session_id, observation.sequence) {
        return tracker.submitted_sequence(&observation.session_id);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(FRAME_SUBMISSION_WINDOW_MS);
    let mut ticker = tokio::time::interval(Duration::from_millis(CONTROL_POLL_MS));
    loop {
        ticker.tick().await;
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        while let Ok(observation) = events.try_recv() {
            record_observation(tracker, queue, observation);
        }
        // The sidecar read is synchronous filesystem I/O; it runs on the blocking pool so this
        // 25 ms poll cadence never stalls a worker of the runtime that serves it.
        let polled_channel = Arc::clone(channel);
        let polled_session = observation.session_id.clone();
        let submitted = match ferryx_foundation::blocking::run_blocking(move || {
            Ok(read_frame_submission(&polled_channel, &polled_session))
        })
        .await
        {
            Ok(submitted) => submitted,
            // A blocking read that cannot complete is "no evidence observed yet", never a pass.
            Err(_) => None,
        };
        if let Some(covered) = submitted {
            tracker.note_frame(&observation.session_id, covered);
        }
        if tracker.submitted_covering(&observation.session_id, observation.sequence) {
            return tracker.submitted_sequence(&observation.session_id);
        }
    }
}

#[derive(Debug, Clone)]
pub struct OwnedStopOutcome {
    pub session_id: String,
    pub suspend_pid: u32,
    pub resume_pid: u32,
    pub incarnation: String,
    pub actuated_at_unix_ms: u64,
    pub resumed: bool,
    pub resume_probe_state: &'static str,
    pub resume_identity_matches: bool,
    pub verified_actuation_receipt: bool,
}

#[derive(Debug, Clone)]
pub struct ExternalStopOutcome {
    pub session_id: Option<String>,
    pub pid: Option<u32>,
    pub incarnation: Option<String>,
    pub source: &'static str,
    pub probe_state: &'static str,
    pub auto_resumed: bool,
    pub reason: Option<&'static str>,
}

/// `None` means the ownership classification could not be observed at all.
pub fn probe_state_for(classification: Option<SuspensionSource>) -> &'static str {
    match classification {
        Some(SuspensionSource::FerryxOwned) => "owned",
        Some(SuspensionSource::External) => "stopped",
        Some(SuspensionSource::Unknown) => "running",
        None => "unobserved",
    }
}

/// Runner field mapping for the suspension receipt. The frozen runner asserts
/// `externallyStoppedProbeState`, `externallyStoppedAutoResumed`,
/// `ownedSuspendPid`/`ownedResumePid`, `ownedResumed` and
/// `verifiedActuationReceipt` on this single line.
pub fn suspension_receipt_payload(
    owned: &OwnedStopOutcome,
    external: &ExternalStopOutcome,
) -> Value {
    json!({
        "sessionId": owned.session_id,
        "ownedSessionId": owned.session_id,
        "ownedSource": "ferryx-owned",
        "ownedSuspendPid": owned.suspend_pid,
        "ownedResumePid": owned.resume_pid,
        "ownedResumed": owned.resumed,
        "ownedIncarnation": owned.incarnation,
        "ownedActuatedAtUnixMs": owned.actuated_at_unix_ms,
        "ownedResumeProbeState": owned.resume_probe_state,
        "ownedResumeIdentityMatches": owned.resume_identity_matches,
        "verifiedActuationReceipt": owned.verified_actuation_receipt,
        "externallyStoppedSessionId": external.session_id,
        "externallyStoppedPid": external.pid,
        "externallyStoppedIncarnation": external.incarnation,
        "externallyStoppedSource": external.source,
        "externallyStoppedProbeState": external.probe_state,
        "externallyStoppedAutoResumed": external.auto_resumed,
        "externalStopReason": external.reason,
        "ownershipClassification": {
            "owned": "ferryx-owned",
            "external": external.source,
        },
        "producerComponent": SUSPENSION_PRODUCER,
        "actuationSource": "terminal/service.rs::suspend_verified_session",
    })
}

async fn suspension_check_watch(service: TerminalService, channel: Arc<QaBarrierChannel>) {
    let Some(path) =
        barrier_dir().map(|dir| dir.join(format!("{SUSPENSION_CHECK_COMMAND}.request.json")))
    else {
        return;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_millis(SUSPENSION_CHECK_WINDOW_MS);
    let mut ticker = tokio::time::interval(Duration::from_millis(CONTROL_POLL_MS));
    loop {
        ticker.tick().await;
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let Ok(request) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if request.get("name").and_then(Value::as_str) != Some(SUSPENSION_CHECK_COMMAND) {
            continue;
        }
        if request.get("runId").and_then(Value::as_str) != Some(channel.run_id()) {
            continue;
        }
        let Some(operation_id) = channel.operation_id() else {
            continue;
        };
        if request.get("operationId").and_then(Value::as_str) != Some(operation_id.as_str()) {
            continue;
        }
        run_suspension_ownership_check(&service, &channel).await;
        return;
    }
}

/// Real suspension-ownership check against this daemon's own local PTYs.
///
/// The owned part goes through the production actuation path
/// (`TerminalService::suspend_verified_session` -> `resume_owned_session`), so a
/// receipt exists only after a successful, identity-verified OS actuation. The
/// external part observes a really stopped, unowned local session and runs the
/// product's auto-resume decision against it: it must refuse, and the process
/// must still be stopped afterwards.
async fn run_suspension_ownership_check(
    service: &TerminalService,
    channel: &Arc<QaBarrierChannel>,
) {
    let mut owned_candidate: Option<(String, SuspensionTarget)> = None;
    let mut external_candidate: Option<(String, SuspensionTarget)> = None;
    for session_id in service.pty_manager().list_sessions() {
        let Some(session) = service.get_session(&session_id) else {
            continue;
        };
        let Ok(target) = blocking_suspension_target(&session).await else {
            continue;
        };
        let classification = blocking_classification(&target).await;
        match classification {
            Ok(SuspensionSource::Unknown) if owned_candidate.is_none() => {
                owned_candidate = Some((session_id, target));
            }
            Ok(SuspensionSource::External) if external_candidate.is_none() => {
                external_candidate = Some((session_id, target));
            }
            _ => {}
        }
    }

    let Some((owned_session_id, owned_target)) = owned_candidate else {
        eprintln!(
            "FERRYX_QA_SUSPENSION_UNSETTLED: no running local PTY session with a verifiable suspension identity"
        );
        return;
    };

    let receipt = match service
        .suspend_verified_session(&owned_session_id, owned_target.clone())
        .await
    {
        Ok(receipt) => receipt,
        Err(error) => {
            eprintln!(
                "FERRYX_QA_SUSPENSION_UNSETTLED: owned actuation failed for '{owned_session_id}': {error}"
            );
            return;
        }
    };
    let verified = receipt.source == SuspensionSource::FerryxOwned
        && receipt.pid == owned_target.pid
        && receipt.incarnation == owned_target.incarnation;
    if !verified {
        eprintln!(
            "FERRYX_QA_SUSPENSION_UNSETTLED: actuation receipt did not verify the requested identity"
        );
        return;
    }

    if let Err(error) = service
        .resume_owned_session(&owned_session_id, owned_target.clone())
        .await
    {
        eprintln!(
            "FERRYX_QA_SUSPENSION_UNSETTLED: owned auto-resume failed for '{owned_session_id}': {error}"
        );
        return;
    }

    let (resume_pid, resume_identity_matches, resume_probe_state) =
        match service.get_session(&owned_session_id) {
            Some(session) => match blocking_suspension_target(&session).await {
                Ok(after) => {
                    let probe_state = probe_state_for(blocking_classification(&after).await.ok());
                    (after.pid, after == owned_target, probe_state)
                }
                Err(_) => (owned_target.pid, false, "unobserved"),
            },
            None => (owned_target.pid, false, "unobserved"),
        };

    let external = match external_candidate {
        Some((session_id, target)) => {
            let auto_resumed = blocking_auto_resume(&target).await.is_ok();
            let probe_state = probe_state_for(blocking_classification(&target).await.ok());
            ExternalStopOutcome {
                session_id: Some(session_id),
                pid: Some(target.pid),
                incarnation: Some(target.incarnation.clone()),
                source: "external",
                probe_state,
                auto_resumed,
                reason: None,
            }
        }
        None => ExternalStopOutcome {
            session_id: None,
            pid: None,
            incarnation: None,
            source: "unobserved",
            probe_state: "unobserved",
            auto_resumed: false,
            reason: Some("no-unowned-stopped-local-session"),
        },
    };

    let owned = OwnedStopOutcome {
        session_id: owned_session_id,
        suspend_pid: owned_target.pid,
        resume_pid,
        incarnation: owned_target.incarnation.clone(),
        actuated_at_unix_ms: receipt.actuated_at_unix_ms,
        resumed: resume_probe_state == "running",
        resume_probe_state,
        resume_identity_matches,
        verified_actuation_receipt: true,
    };
    let payload = suspension_receipt_payload(&owned, &external);
    if !append_receipt(channel, SUSPENSION_RECEIPT, payload).await {
        eprintln!("FERRYX_QA_SUSPENSION_UNSETTLED: no operation nonce to correlate the receipt");
    }
}

async fn blocking_suspension_target(session: &Arc<PtySession>) -> Result<SuspensionTarget, String> {
    let session = Arc::clone(session);
    ferryx_foundation::blocking::run_blocking(move || {
        session
            .suspension_target()
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .map_err(|error| error.to_string())
}

async fn blocking_classification(target: &SuspensionTarget) -> Result<SuspensionSource, String> {
    let target = target.clone();
    ferryx_foundation::blocking::run_blocking(move || {
        classify_stop_source(&target).map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .map_err(|error| error.to_string())
}

async fn blocking_auto_resume(target: &SuspensionTarget) -> Result<(), String> {
    let target = target.clone();
    ferryx_foundation::blocking::run_blocking(move || {
        auto_resume_suspension(&target, classify_stop_source, resume_owned)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// `exercise-eof` -> `eof-handled`
//
// The runner's step 4 ends one owned output stream and asserts two things about
// the product's own EOF handling: that the EOF was really observed
// (`eofObserved`) and that no replacement PTY was created (`newPtyCreated`).
//
// Both halves are product observations of the QA lane's OWN stream. The lane
// spawns a real local PTY through the production service path (never the
// runner's pane), subscribes to its output stream through the production attach
// path before the stream ends, and then lets the shell exit - so the PTY reader
// reaches its real end of file, the output pump finishes (the same
// end-of-stream signal `daemon/session_service.rs` consumes), the session hub is
// removed (the hub's EOF path: every real subscriber's stream closes) and the
// lifecycle watcher finalizes the natural exit. The receipt is settled from
// those observations only, and `newPtyCreated` is a measurement of this
// process's real PTY accounting, never a constant.

/// One real observation of the QA-owned output stream's end. Every field is a
/// value this process measured; nothing is inferred from the request.
#[derive(Debug, Clone)]
pub struct EofObservation {
    pub session_id: String,
    /// The hub's EOF path: the QA-owned subscription really reached `Closed`.
    pub stream_closed: bool,
    /// The PTY reader really reached the end of the stream. This is the
    /// session's own `reader_finished` flag, set only when its read loop ends,
    /// so a reader that is merely idle can never satisfy it.
    pub reader_finished: bool,
    pub hub_session_removed: bool,
    /// The lifecycle watcher's own settlement: the session left the registry.
    pub session_removed_from_registry: bool,
    pub pty_created_for_session_before: u64,
    pub pty_created_for_session_after: u64,
    pub pty_created_total_before: u64,
    pub pty_created_total_after: u64,
    pub live_sessions_before: usize,
    pub live_sessions_after: usize,
    pub eof_latency_ms: u64,
}

impl EofObservation {
    /// `eofObserved`: the stream really closed AND its reader really finished.
    /// Anything less is an unobserved EOF and settles no receipt.
    pub(crate) fn eof_observed(&self) -> bool {
        self.stream_closed && self.reader_finished
    }

    /// The runner's invariant, measured from real accounting: ending the stream
    /// must not have created a PTY - neither a replacement for the ended session
    /// nor any other new local PTY of this daemon. A replacement under the same
    /// id moves the per-session count; one under a new id moves the live-session
    /// census.
    pub(crate) fn new_pty_created(&self) -> bool {
        self.pty_created_for_session_after > self.pty_created_for_session_before
            || self.live_sessions_after > self.live_sessions_before
    }
}

/// Runner field mapping for the `eof-handled` receipt: `eofObserved` and
/// `newPtyCreated` are the fields the frozen runner asserts on, and every other
/// field is the evidence those two rest on.
pub fn eof_handled_payload(observation: &EofObservation) -> Value {
    let stream_closed_reason = if observation.stream_closed {
        json!("hub-subscription-closed")
    } else {
        Value::Null
    };
    json!({
        "sessionId": observation.session_id,
        "backendSessionId": observation.session_id,
        "action": EOF_ACTION_END_OUTPUT_STREAM,
        "stream": "owned-output-stream",
        "eofObserved": observation.eof_observed(),
        "streamClosed": observation.stream_closed,
        "streamClosedReason": stream_closed_reason,
        "readerFinished": observation.reader_finished,
        "hubSessionRemoved": observation.hub_session_removed,
        "sessionRemovedFromRegistry": observation.session_removed_from_registry,
        "newPtyCreated": observation.new_pty_created(),
        "ptyCreatedCount": observation.pty_created_for_session_after,
        "ptyCreatedCountBefore": observation.pty_created_for_session_before,
        "ptyCreatedTotalBefore": observation.pty_created_total_before,
        "ptyCreatedTotalAfter": observation.pty_created_total_after,
        "ptyCreationBaseline": "per-session creations of the QA-owned session plus this daemon's live-session census, measured after the QA-owned session existed and before its stream was ended",
        "liveSessionsBefore": observation.live_sessions_before,
        "liveSessionsAfter": observation.live_sessions_after,
        "eofLatencyMs": observation.eof_latency_ms,
        "stage": EOF_HANDLED_RECEIPT,
        "producerComponent": EOF_PRODUCER,
    })
}

/// A control that does not echo this run's and operation's nonces, or that is
/// addressed to another command, is never honored.
pub fn read_correlated_command(
    dir: &Path,
    name: &str,
    channel: &QaBarrierChannel,
) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join(format!("{name}.request.json"))).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    if value.get("name").and_then(Value::as_str) != Some(name) {
        return None;
    }
    if value.get("runId").and_then(Value::as_str) != Some(channel.run_id()) {
        return None;
    }
    let expected = channel.operation_id()?;
    if value.get("operationId").and_then(Value::as_str) != Some(expected.as_str()) {
        return None;
    }
    Some(value)
}

/// Bounded settle of the lifecycle watcher's registry cleanup. The receipt is
/// not gated on this (it is gated on the two real EOF observations), so a slow
/// cleanup is reported truthfully instead of being waited out.
async fn wait_for_registry_removal(service: &TerminalService, session_id: &str) -> bool {
    let deadline =
        tokio::time::Instant::now() + Duration::from_millis(EOF_REGISTRY_SETTLE_WINDOW_MS);
    let mut ticker = tokio::time::interval(Duration::from_millis(EOF_REGISTRY_TICK_MS));
    loop {
        if service.get_session(session_id).is_none() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        ticker.tick().await;
    }
}

async fn exercise_eof_watch(service: TerminalService, channel: Arc<QaBarrierChannel>) {
    let Some(dir) = barrier_dir() else {
        return;
    };
    exercise_eof_watch_in(dir, service, channel).await;
}

/// The consumer's whole path, with the control directory injected so the boot
/// decision and the consumer are testable without mutating the process env.
/// Only a correlated `end-output-stream` control is honored; a second issue of
/// the same control (same `issuedAt`) is not replayed.
pub async fn exercise_eof_watch_in(
    dir: PathBuf,
    service: TerminalService,
    channel: Arc<QaBarrierChannel>,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(EXERCISE_EOF_WINDOW_MS);
    let mut ticker = tokio::time::interval(Duration::from_millis(CONTROL_POLL_MS));
    let mut handled: Option<String> = None;
    loop {
        ticker.tick().await;
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        let Some(request) = ({
            // Same rule as the frame-side read above: this poll runs on the runtime that serves
            // the 25 ms cadence, so the synchronous sidecar read goes to the blocking pool.
            let polled_dir = dir.clone();
            let polled_channel = Arc::clone(&channel);
            match ferryx_foundation::blocking::run_blocking(move || {
                Ok(read_correlated_command(
                    &polled_dir,
                    EXERCISE_EOF_COMMAND,
                    &polled_channel,
                ))
            })
            .await
            {
                Ok(request) => request,
                // A blocking read that cannot complete is "no control observed yet", never a pass.
                Err(_) => None,
            }
        }) else {
            continue;
        };
        let issued = request
            .get("issuedAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if handled.as_deref() == Some(issued.as_str()) {
            continue;
        }
        handled = Some(issued);
        if request.get("action").and_then(Value::as_str) != Some(EOF_ACTION_END_OUTPUT_STREAM) {
            eprintln!(
                "FERRYX_QA_EOF_UNSETTLED: unsupported exercise-eof action {:?}",
                request.get("action")
            );
            continue;
        }
        if let Err(error) = end_owned_output_stream(&service, &channel).await {
            // Through the daemon's own logger, not `eprintln!`: the daemon's stderr is a pipe
            // nothing drains and a failed write there PANICS the task, destroying the very
            // diagnosis this line carries. The runner archives this log (`archiveDaemonLog`).
            tracing::warn!(target: "ferryx_qa_liveness", "FERRYX_QA_EOF_UNSETTLED: {error}");
        }
    }
}

/// Ends ONE QA-owned output stream through the production paths and settles
/// `eof-handled` from what the product really did. The runner's own pane is
/// never touched: this lane owns the session it ends.
async fn end_owned_output_stream(
    service: &TerminalService,
    channel: &Arc<QaBarrierChannel>,
) -> Result<(), String> {
    // 1. A real local PTY owned by this QA lane, through the production spawn
    //    path. Its stream is the one the runner's step 4 ends.
    let (session_id, mut lifecycle) = service
        .spawn_shell(EOF_COLS, EOF_ROWS)
        .map_err(|error| format!("QA-owned session spawn failed: {error}"))?;
    let Some(session) = service.get_session(&session_id) else {
        return Err(format!(
            "QA-owned session '{session_id}' is not in this daemon's registry"
        ));
    };
    // 2. Subscribe through the production attach path BEFORE the stream ends, so
    //    the end is observed and never raced.
    let attachment = service
        .attach_with_sequence(&session_id, None)
        .map_err(|error| format!("QA-owned stream subscribe failed: {error}"))?;
    // The snapshot carries whatever the shell published before this subscription, so the startup
    // query is searched in BOTH it and the live receiver.
    let mut seen: Vec<u8> = attachment.snapshot.history;
    let mut stream = attachment.receiver;

    // Answer the shell's startup VT queries. A terminal answers these, and for its QA-owned
    // session this lane IS the terminal: the app's native surface host answers them for
    // production panes, but only for a session it was told is starting up, and this session is
    // spawned in the daemon where no surface host exists. Measured without this: the shell never
    // reached a prompt, never read the `exit` below, and no EOF was ever observed.
    let answers: [(&[u8], &[u8]); 2] = [
        (b"\x1b[6n", b"\x1b[1;1R"), // DSR cursor position
        (b"\x1b[c", b"\x1b[?1;2c"), // primary device attributes
    ];
    let query_deadline =
        tokio::time::Instant::now() + Duration::from_millis(EOF_STARTUP_QUERY_WINDOW_MS);
    let mut answered = false;
    loop {
        for (query, answer) in answers {
            if seen.windows(query.len()).any(|window| window == query) {
                if service.write_input(&session_id, answer).is_ok() {
                    answered = true;
                }
                seen.clear();
            }
        }
        let now = tokio::time::Instant::now();
        if now >= query_deadline {
            break;
        }
        match tokio::time::timeout(query_deadline.saturating_duration_since(now), stream.recv())
            .await
        {
            Ok(Ok(chunk)) => {
                seen.extend_from_slice(&chunk.bytes);
                if answered {
                    break;
                }
            }
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    tracing::info!(target: "ferryx_qa_eof", answered, "startup query phase done");

    let (pty_created_for_session_before, pty_created_total_before) =
        pty_created_counts(&session_id);
    let live_sessions_before = service.list_sessions().len();

    // 3. End the stream: the shell exits, so the PTY reader reaches the end of
    //    its stream and stops.
    let started = tokio::time::Instant::now();
    if let Err(error) = service.write_input(&session_id, EOF_EXIT_INPUT) {
        let _ = service.close_session(&session_id).await;
        return Err(format!("ending the QA-owned stream failed: {error}"));
    }

    // 4. The product's own end-of-stream signal: the output pump holds this
    //    watch sender and drops it when the session's output stream is over.
    //    Either a change or the sender's drop means the pump finished; only the
    //    deadline means the stream is still open.
    let stream_ended = tokio::time::timeout(
        Duration::from_millis(EOF_STREAM_END_WINDOW_MS),
        lifecycle.changed(),
    )
    .await
    .is_ok();

    // 5. The hub's EOF path: the session hub was removed, so this real
    //    subscription reaches `Closed`. Real output before the end is drained,
    //    never skipped.
    let stream_closed = if stream_ended {
        matches!(
            tokio::time::timeout(Duration::from_millis(EOF_HUB_CLOSE_WINDOW_MS), async {
                loop {
                    match stream.recv().await {
                        Ok(_) => continue,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return true,
                    }
                }
            })
            .await,
            Ok(true)
        )
    } else {
        false
    };

    // 6. The lifecycle watcher's own settlement of the natural exit.
    let reader_finished = session.is_reader_finished();
    let session_removed_from_registry = wait_for_registry_removal(service, &session_id).await;
    let hub_session_removed = !service.output_hub().has_session(&session_id);
    let eof_latency_ms = started.elapsed().as_millis() as u64;

    let (pty_created_for_session_after, pty_created_total_after) = pty_created_counts(&session_id);
    let live_sessions_after = service.list_sessions().len();
    let observation = EofObservation {
        session_id: session_id.clone(),
        stream_closed,
        reader_finished,
        hub_session_removed,
        session_removed_from_registry,
        pty_created_for_session_before,
        pty_created_for_session_after,
        pty_created_total_before,
        pty_created_total_after,
        live_sessions_before,
        live_sessions_after,
        eof_latency_ms,
    };
    if !observation.eof_observed() {
        // The truth is the negative: no EOF was observed, so no receipt is
        // settled (the runner's own bound then fails the scenario). The QA-owned
        // session is released so an unobserved stream leaves nothing behind.
        let _ = service.close_session(&session_id).await;
        return Err(format!(
            "no EOF was observed on the QA-owned stream (streamClosed={stream_closed}, readerFinished={reader_finished}, registryRemoved={session_removed_from_registry})"
        ));
    }
    let payload = eof_handled_payload(&observation);
    if !append_receipt(channel, EOF_HANDLED_RECEIPT, payload).await {
        return Err("no operation nonce to correlate the eof-handled receipt".into());
    }
    Ok(())
}
