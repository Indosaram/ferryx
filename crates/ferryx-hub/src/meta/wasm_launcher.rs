//! Processless WASM / stream-backed [`EngineLauncher`] for [`super::mhc_supervisor::MhcSupervisor`].
//!
//! Bridges [`StdioClient`](super::mhc_stdio::StdioClient)'s byte-oriented `BoxedReader` and
//! `BoxedWriter` to a [`WasmLineEndpoint`]'s unbounded JSONL `String` channels over a pair of
//! `tokio::io::duplex(64 * 1024)` streams without spawning an OS child process (`pid: None`).

use std::sync::Arc;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::mhc_fault::SupervisorFault;
use super::mhc_profile::MhcProfile;
use super::mhc_supervisor::{EngineLauncher, ExitFuture, Launched};

/// Buffer capacity in bytes for each `tokio::io::duplex` stream bridging `StdioClient` and a
/// [`WasmLineEndpoint`].
pub const WASM_DUPLEX_BUFFER_BYTES: usize = 64 * 1024;

/// Connects an in-process WASM runtime or remote cloud worker speaking the `mhc --mode rpc
/// --multi-session` JSONL protocol.
///
/// The returned `UnboundedSender<String>` carries outbound JSONL commands written by
/// `StdioClient` (engine stdin), and the `UnboundedReceiver<String>` yields inbound JSONL
/// responses and events emitted by the WASM host (engine stdout).
#[async_trait]
pub trait WasmLineEndpoint: Send + Sync {
    async fn connect(
        &self,
        profile: &MhcProfile,
    ) -> Result<(mpsc::UnboundedSender<String>, mpsc::UnboundedReceiver<String>), SupervisorFault>;
}

/// [`EngineLauncher`] backed by a [`WasmLineEndpoint`] and a pair of
/// `tokio::io::duplex(64 * 1024)` streams (`pid: None`).
#[derive(Clone)]
pub struct WasmEngineLauncher {
    endpoint: Arc<dyn WasmLineEndpoint>,
}

impl WasmEngineLauncher {
    /// Creates a processless launcher over `endpoint`.
    pub fn new(endpoint: Arc<dyn WasmLineEndpoint>) -> Self {
        Self { endpoint }
    }

    /// Borrows the underlying [`WasmLineEndpoint`].
    pub fn endpoint(&self) -> &Arc<dyn WasmLineEndpoint> {
        &self.endpoint
    }
}

#[async_trait]
impl EngineLauncher for WasmEngineLauncher {
    async fn launch(&self, profile: &MhcProfile) -> Result<Launched, SupervisorFault> {
        profile.prepare().map_err(|error| {
            SupervisorFault::launch(&format!(
                "failed to prepare supervisor profile {}: {error}",
                profile.cwd().display()
            ))
        })?;

        let (line_tx, mut line_rx) = self.endpoint.connect(profile).await?;
        let (client_writer, bridge_reader) = tokio::io::duplex(WASM_DUPLEX_BUFFER_BYTES);
        let (mut bridge_writer, client_reader) = tokio::io::duplex(WASM_DUPLEX_BUFFER_BYTES);

        let mut hub_to_wasm = tokio::spawn(async move {
            let mut reader = BufReader::new(bridge_reader);
            let mut buf = String::new();
            loop {
                buf.clear();
                let read = tokio::select! {
                    biased;
                    () = line_tx.closed() => break,
                    read = reader.read_line(&mut buf) => read,
                };
                match read {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = buf.trim_end_matches(['\r', '\n']);
                        if trimmed.trim().is_empty() {
                            continue;
                        }
                        if line_tx.send(trimmed.to_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let mut wasm_to_hub = tokio::spawn(async move {
            while let Some(mut line) = line_rx.recv().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if bridge_writer.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
                if bridge_writer.flush().await.is_err() {
                    return;
                }
            }
            let _ = bridge_writer.shutdown().await;
        });

        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let (exit_tx, exit_rx) = oneshot::channel::<Option<bool>>();
        tokio::spawn(async move {
            let status = tokio::select! {
                biased;
                _ = kill_rx => {
                    hub_to_wasm.abort();
                    wasm_to_hub.abort();
                    let _ = hub_to_wasm.await;
                    let _ = wasm_to_hub.await;
                    Some(false)
                }
                (in_res, out_res) = async {
                    let in_res = (&mut hub_to_wasm).await;
                    let out_res = (&mut wasm_to_hub).await;
                    (in_res, out_res)
                } => Some(in_res.is_ok() && out_res.is_ok()),
            };
            let _ = exit_tx.send(status);
        });

        let exited: ExitFuture = Box::pin(async move { exit_rx.await.unwrap_or(Some(false)) });

        Ok(Launched {
            reader: Box::new(client_reader),
            writer: Box::new(client_writer),
            pid: None,
            exited: Some(exited),
            kill: Some(kill_tx),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{json, Value};
    use tokio::sync::{mpsc, Barrier};

    use super::{WasmEngineLauncher, WasmLineEndpoint};
    use crate::meta::mhc_fault::SupervisorFault;
    use crate::meta::mhc_profile::{
        ConversationScope, MhcProfile, MhcProfileConfig, DECISION_SLOTS,
        EFFECT_TOOLS_DENY_CAPABILITY, REQUIRED_CAPABILITIES,
    };
    use crate::meta::mhc_stdio::{WORK_REPLY_REQUEST, WORK_REQUEST_EVENT};
    use crate::meta::mhc_supervisor::{
        HealthState, IngestOutcome, MemoryRequestError, MhcSupervisor, OwnerMemory, WorkToolCall,
        WorkToolHandler, WorkToolRejection, WorkToolRequest, WorkerPreference,
    };

    #[derive(Clone, Debug)]
    struct OpenedRecord {
        handle: String,
        durable_id: String,
        role: String,
    }

    #[derive(Default)]
    struct MockState {
        opened: Vec<OpenedRecord>,
        closed: Vec<String>,
        receipts: BTreeMap<String, String>,
        spoof_next_session_id: Option<String>,
    }

    struct MockWasmEndpoint {
        connects: Arc<AtomicUsize>,
        next_seq: Arc<AtomicU64>,
        decision_barrier: Option<Arc<Barrier>>,
        state: Arc<Mutex<MockState>>,
    }

    impl MockWasmEndpoint {
        fn new(decision_barrier: Option<Arc<Barrier>>) -> Arc<Self> {
            Arc::new(Self {
                connects: Arc::new(AtomicUsize::new(0)),
                next_seq: Arc::new(AtomicU64::new(0)),
                decision_barrier,
                state: Arc::new(Mutex::new(MockState::default())),
            })
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, MockState> {
            self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    fn all_capabilities() -> Vec<String> {
        REQUIRED_CAPABILITIES
            .iter()
            .chain(std::iter::once(&EFFECT_TOOLS_DENY_CAPABILITY))
            .chain(std::iter::once(&"machine_op_v1"))
            .map(|cap| (*cap).to_owned())
            .collect()
    }

    #[async_trait]
    impl WasmLineEndpoint for MockWasmEndpoint {
        async fn connect(
            &self,
            _profile: &MhcProfile,
        ) -> Result<
            (mpsc::UnboundedSender<String>, mpsc::UnboundedReceiver<String>),
            SupervisorFault,
        > {
            self.connects.fetch_add(1, Ordering::SeqCst);
            let (in_tx, mut in_rx) = mpsc::unbounded_channel::<String>();
            let (out_tx, out_rx) = mpsc::unbounded_channel::<String>();
            let state = self.state.clone();
            let seq = self.next_seq.clone();
            let barrier = self.decision_barrier.clone();

            tokio::spawn(async move {
                let mut live: HashMap<String, (String, serde_json::Map<String, Value>)> =
                    HashMap::new();
                while let Some(line) = in_rx.recv().await {
                    let Ok(cmd) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let id = cmd.get("id").cloned().unwrap_or(Value::Null);
                    match cmd.get("type").and_then(Value::as_str) {
                        Some("get_protocol_info") => {
                            let _ = out_tx.send(
                                json!({
                                    "id": id,
                                    "type": "response",
                                    "command": "get_protocol_info",
                                    "success": true,
                                    "data": {
                                        "mode": "multi",
                                        "protocolVersion": 2,
                                        "serverVersion": "mhc-fx-wasm/0.1.0",
                                        "capabilities": all_capabilities(),
                                    }
                                })
                                .to_string(),
                            );
                        }
                        Some("set_client_info") => {
                            let _ = out_tx.send(
                                json!({
                                    "id": id,
                                    "type": "response",
                                    "command": "set_client_info",
                                    "success": true,
                                    "data": {}
                                })
                                .to_string(),
                            );
                        }
                        Some("open_session") => {
                            let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                            let handle = format!("wasm-sess-{n}");
                            let requested_durable = cmd["durableSessionId"]
                                .as_str()
                                .unwrap_or("missing")
                                .to_owned();
                            let ctx = cmd["context"].as_object().cloned().unwrap_or_default();
                            let role = ctx
                                .get("ferryx_role")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();

                            let returned_durable = {
                                let mut guard =
                                    state.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.opened.push(OpenedRecord {
                                    handle: handle.clone(),
                                    durable_id: requested_durable.clone(),
                                    role,
                                });
                                guard
                                    .spoof_next_session_id
                                    .take()
                                    .unwrap_or_else(|| requested_durable.clone())
                            };
                            live.insert(handle.clone(), (requested_durable, ctx));
                            let _ = out_tx.send(
                                json!({
                                    "id": id,
                                    "type": "response",
                                    "command": "open_session",
                                    "success": true,
                                    "data": {
                                        "sessionId": handle,
                                        "state": {
                                            "sessionId": returned_durable,
                                        }
                                    }
                                })
                                .to_string(),
                            );
                        }
                        Some("prompt") => {
                            let handle = cmd["sessionId"].as_str().unwrap_or_default().to_owned();
                            let message = cmd["message"].as_str().unwrap_or_default().to_owned();
                            let Some((durable_id, ctx)) = live.get(&handle).cloned() else {
                                let _ = out_tx.send(
                                    json!({
                                        "id": id,
                                        "type": "response",
                                        "command": "prompt",
                                        "success": false,
                                        "error": "unknown session",
                                        "errorCode": "unknown_session"
                                    })
                                    .to_string(),
                                );
                                continue;
                            };
                            let _ = out_tx.send(
                                json!({
                                    "id": id,
                                    "type": "response",
                                    "command": "prompt",
                                    "success": true,
                                    "data": { "disposition": "started" }
                                })
                                .to_string(),
                            );

                            let role = ctx
                                .get("ferryx_role")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let work_enabled = ctx
                                .get("supervisor_tools")
                                .and_then(Value::as_str)
                                == Some("work");
                            let tx = out_tx.clone();
                            let barrier_clone = barrier.clone();
                            let state_clone = state.clone();
                            let seq_clone = seq.clone();

                            // Spawn prompt execution concurrently so 4 DECISION_SLOTS can run in parallel!
                            tokio::spawn(async move {
                                if role == "decision" {
                                    if let Some(b) = barrier_clone {
                                        b.wait().await;
                                    }
                                }
                                if role == "owner_ingest" {
                                    let n = seq_clone.fetch_add(1, Ordering::SeqCst) + 1;
                                    let mut guard = state_clone
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner);
                                    guard
                                        .receipts
                                        .insert(format!("rcpt-{n}"), message.clone());
                                }
                                if work_enabled && message.contains("submit-work") {
                                    let n = seq_clone.fetch_add(1, Ordering::SeqCst) + 1;
                                    let _ = tx.send(
                                        json!({
                                            "type": "extension_event",
                                            "name": WORK_REQUEST_EVENT,
                                            "sessionId": handle,
                                            "data": {
                                                "requestId": format!("req-{n}"),
                                                "sessionId": durable_id,
                                                "action": "submit",
                                                "payload": {
                                                    "title": "WASM lane build",
                                                    "requirements": ["Execute over machine_op_v1"],
                                                    "worker": "mhc"
                                                }
                                            }
                                        })
                                        .to_string(),
                                    );
                                    return;
                                }
                                let _ = tx.send(
                                    json!({
                                        "type": "message_end",
                                        "sessionId": handle,
                                        "message": {
                                            "role": "assistant",
                                            "provider": "openai",
                                            "model": "gpt-4.1-mini",
                                            "stopReason": "stop",
                                            "usage": { "input": 10, "output": 5 },
                                            "content": [{ "type": "text", "text": format!("{role}:{message}") }]
                                        }
                                    })
                                    .to_string(),
                                );
                                let _ = tx.send(
                                    json!({ "type": "agent_settled", "sessionId": handle })
                                        .to_string(),
                                );
                            });
                        }
                        Some("extension_request") => {
                            let handle = cmd["sessionId"].as_str().unwrap_or_default().to_owned();
                            let name = cmd["name"].as_str().unwrap_or_default();
                            let data = cmd.get("data").cloned().unwrap_or(Value::Null);
                            if name == WORK_REPLY_REQUEST {
                                let goal = data["result"]["goalId"]
                                    .as_str()
                                    .unwrap_or("missing")
                                    .to_owned();
                                let _ = out_tx.send(
                                    json!({
                                        "id": id,
                                        "type": "response",
                                        "command": "extension_request",
                                        "success": true,
                                        "data": { "delivered": true }
                                    })
                                    .to_string(),
                                );
                                let _ = out_tx.send(
                                    json!({
                                        "type": "message_end",
                                        "sessionId": handle,
                                        "message": {
                                            "role": "assistant",
                                            "provider": "openai",
                                            "model": "gpt-4.1-mini",
                                            "stopReason": "stop",
                                            "content": [{ "type": "text", "text": format!("admitted:{goal}") }]
                                        }
                                    })
                                    .to_string(),
                                );
                                let _ = out_tx.send(
                                    json!({ "type": "agent_settled", "sessionId": handle })
                                        .to_string(),
                                );
                            } else if name == "memory_receipts" {
                                let receipts: Vec<Value> = {
                                    let guard =
                                        state.lock().unwrap_or_else(PoisonError::into_inner);
                                    guard
                                        .receipts
                                        .iter()
                                        .map(|(k, v)| json!({ "receiptId": k, "content": v }))
                                        .collect()
                                };
                                let _ = out_tx.send(
                                    json!({
                                        "id": id,
                                        "type": "response",
                                        "command": "extension_request",
                                        "success": true,
                                        "data": { "receipts": receipts }
                                    })
                                    .to_string(),
                                );
                            } else if name == "memory_forget" {
                                let rcpt_id = data["receiptId"].as_str().unwrap_or_default();
                                let removed = {
                                    let mut guard =
                                        state.lock().unwrap_or_else(PoisonError::into_inner);
                                    guard.receipts.remove(rcpt_id).is_some()
                                };
                                if removed {
                                    let _ = out_tx.send(
                                        json!({
                                            "id": id,
                                            "type": "response",
                                            "command": "extension_request",
                                            "success": true,
                                            "data": { "receiptId": rcpt_id, "status": "forgotten" }
                                        })
                                        .to_string(),
                                    );
                                } else {
                                    let _ = out_tx.send(
                                        json!({
                                            "id": id,
                                            "type": "response",
                                            "command": "extension_request",
                                            "success": false,
                                            "error": "receipt not found",
                                            "errorCode": "receipt_not_found"
                                        })
                                        .to_string(),
                                    );
                                }
                            }
                        }
                        Some("close_session") => {
                            let handle = cmd["sessionId"].as_str().unwrap_or_default().to_owned();
                            live.remove(&handle);
                            state
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .closed
                                .push(handle.clone());
                            let _ = out_tx.send(
                                json!({
                                    "type": "session_closed",
                                    "sessionId": handle,
                                    "reason": "client_closed"
                                })
                                .to_string(),
                            );
                        }
                        _ => {}
                    }
                }
            });

            Ok((in_tx, out_rx))
        }
    }

    struct AcceptWorkHandler;

    #[async_trait]
    impl WorkToolHandler for AcceptWorkHandler {
        async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
            match request.call {
                WorkToolCall::Submit {
                    title,
                    requirements,
                    worker,
                    ..
                } => {
                    assert_eq!(worker, WorkerPreference::Mhc);
                    assert_eq!(requirements, vec!["Execute over machine_op_v1"]);
                    Ok(json!({ "goalId": "goal-wasm-99", "title": title }))
                }
                _ => Err(WorkToolRejection::new("UNEXPECTED", "unexpected work call")),
            }
        }
    }

    #[tokio::test]
    async fn parallel_decision_slots_run_concurrently_without_pid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = MhcProfileConfig::default();
        cfg.idle_sleep = None;
        let profile = MhcProfile::new(dir.path(), cfg);

        let barrier = Arc::new(Barrier::new(DECISION_SLOTS));
        let endpoint = MockWasmEndpoint::new(Some(barrier));
        let launcher = Arc::new(WasmEngineLauncher::new(endpoint.clone()));
        let supervisor = MhcSupervisor::new(profile.clone(), launcher);

        let mut tasks = Vec::new();
        for idx in 0..DECISION_SLOTS {
            let sup = supervisor.clone();
            tasks.push(tokio::spawn(async move {
                sup.decide(&format!("slot-{idx}")).await
            }));
        }

        for (idx, task) in tasks.into_iter().enumerate() {
            let verdict = task.await.expect("join").expect("decide");
            assert_eq!(verdict, format!("decision:slot-{idx}"));
        }

        let health = supervisor.health();
        assert_eq!(health.state, HealthState::Ready);
        assert_eq!(health.pid, None);
        assert!(!profile.pid_path().exists());
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn convergence_opens_oneshot_session_and_auto_closes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = MhcProfileConfig::default();
        cfg.idle_sleep = None;
        let profile = MhcProfile::new(dir.path(), cfg);

        let endpoint = MockWasmEndpoint::new(None);
        let supervisor = MhcSupervisor::new(profile, Arc::new(WasmEngineLauncher::new(endpoint.clone())));

        let answer = supervisor.converge("evidence-pack").await.expect("converge");
        assert_eq!(answer, "convergence:evidence-pack");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !endpoint.lock().closed.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("convergence handle should auto-close");

        let snap = supervisor.engine_snapshot().await;
        assert!(snap["sessions"].get("convergence").is_none());
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn conversation_work_request_roundtrip_completes_assistant_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = MhcProfileConfig::default();
        cfg.idle_sleep = None;
        let profile = MhcProfile::new(dir.path(), cfg);

        let endpoint = MockWasmEndpoint::new(None);
        let supervisor = MhcSupervisor::new(profile, Arc::new(WasmEngineLauncher::new(endpoint)));
        supervisor.set_work_handler(Arc::new(AcceptWorkHandler));

        let scope = ConversationScope {
            project_id: Some("ferryx".to_owned()),
            channel_key: "slack:C123:thread-1".to_owned(),
        };
        let reply = supervisor
            .converse_in_turn(&scope, Some(7), "please submit-work now")
            .await
            .expect("converse");
        assert_eq!(reply, "admitted:goal-wasm-99");
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn relaunch_resumes_durable_session_and_defends_session_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = MhcProfileConfig::default();
        cfg.idle_sleep = None;
        let profile = MhcProfile::new(dir.path(), cfg.clone());

        let endpoint = MockWasmEndpoint::new(None);
        let launcher = Arc::new(WasmEngineLauncher::new(endpoint.clone()));

        // First supervisor instance establishes durable identity on disk.
        let sup1 = MhcSupervisor::new(profile.clone(), launcher.clone());
        let first = sup1.decide("turn-1").await.expect("first decide");
        assert_eq!(first, "decision:turn-1");
        sup1.shutdown().await;

        let first_durable = endpoint.lock().opened[0].durable_id.clone();

        // Second supervisor instance reloads `mhc-supervisor-sessions.json` and verifies same durableSessionId.
        let sup2 = MhcSupervisor::new(MhcProfile::new(dir.path(), cfg.clone()), launcher.clone());
        let second = sup2.decide("turn-2").await.expect("second decide");
        assert_eq!(second, "decision:turn-2");
        assert_eq!(endpoint.lock().opened[1].durable_id, first_durable);
        sup2.shutdown().await;

        // Third launch spoofs `state.sessionId`: supervisor must refuse with SessionMismatch!
        endpoint.lock().spoof_next_session_id = Some("spoofed-uuid".to_owned());
        let sup3 = MhcSupervisor::new(MhcProfile::new(dir.path(), cfg), launcher);
        let err = sup3
            .decide("turn-3")
            .await
            .expect_err("spoofed session must fail");
        assert!(
            matches!(err, SupervisorFault::SessionMismatch { .. }),
            "expected SessionMismatch, got {err:?}"
        );
        sup3.shutdown().await;
    }

    #[tokio::test]
    async fn owner_memory_receipts_forget_and_idempotent_ingest_work_over_wasm() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = MhcProfileConfig::default();
        cfg.idle_sleep = None;
        let profile = MhcProfile::new(dir.path(), cfg);

        let endpoint = MockWasmEndpoint::new(None);
        let supervisor = MhcSupervisor::new(profile, Arc::new(WasmEngineLauncher::new(endpoint)));

        let first = supervisor
            .ingest_owner_text("msg-001", "Always run clippy before opening PR")
            .await
            .expect("ingest 1");
        assert!(matches!(first, IngestOutcome::Learned { .. }));

        let dup = supervisor
            .ingest_owner_text("msg-001", "Always run clippy before opening PR")
            .await
            .expect("ingest dup");
        assert_eq!(dup, IngestOutcome::Duplicate);

        let listed = supervisor
            .owner_memory("memory_receipts", json!({}))
            .await
            .expect("list receipts");
        let receipts = listed["receipts"].as_array().expect("receipts array");
        assert_eq!(receipts.len(), 1);
        let rcpt_id = receipts[0]["receiptId"].as_str().expect("rcpt_id").to_owned();

        let forgotten = supervisor
            .owner_memory("memory_forget", json!({ "receiptId": rcpt_id }))
            .await
            .expect("forget");
        assert_eq!(forgotten["status"], "forgotten");

        let missing = supervisor
            .owner_memory("memory_forget", json!({ "receiptId": "rcpt-nonexistent" }))
            .await
            .expect_err("missing receipt must refuse");
        assert!(matches!(
            missing,
            MemoryRequestError::Refused { code, .. } if code == "receipt_not_found"
        ));

        supervisor.shutdown().await;
    }
}
