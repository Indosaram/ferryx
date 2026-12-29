//! End-to-end live TCP HTTP verification for the GOAT-inspired supervisor backbone:
//! G1 (BYOK + BYO harness + RuntimeStamp) + G2 (multi-machine FTS5 memory & session sync)
//! + G3 (unified Supervisor Chat API; the standalone `GET /supervisor` page is removed)
//! + holder-only execution with idempotent `requestId` turns.
//!
//! Unix only: the BYO harness under test is `/bin/sh` and the requests go through `curl`.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use tokio::net::TcpListener;

/// Header naming the lease machine id a request runs as.
const MACHINE_HEADER: &str = "x-e2e-machine-id";
/// Header marking a request as served by a standby (the holder gate says no).
const STANDBY_HEADER: &str = "x-e2e-standby";

/// Scopes the holder gate and the machine id to one request, the way the daemon installs them
/// for a generation, without touching process-wide state other tests share.
async fn lease_scope(request: Request, next: Next) -> Response {
    let machine_id = request
        .headers()
        .get(MACHINE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or(ferryx_hub::supervisor_chat::ops::UNLEASED_MACHINE_ID)
        .to_owned();
    let holder = !request.headers().contains_key(STANDBY_HEADER);
    let gate: ferryx_hub::holder::HolderGate = Arc::new(move || holder);
    ferryx_hub::holder::scope(
        gate,
        ferryx_hub::supervisor_chat::ops::scope_machine_id(machine_id, next.run(request)),
    )
    .await
}

fn run_curl(args: &[&str]) -> String {
    let out = Command::new("curl")
        .arg("-sS")
        .arg("-i")
        .arg("--max-time")
        .arg("10")
        .args(args)
        .output()
        .expect("run curl");
    assert!(
        out.status.success(),
        "curl {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn json_body(http_response: &str) -> serde_json::Value {
    let (_, body) = http_response
        .split_once("\r\n\r\n")
        .or_else(|| http_response.split_once("\n\n"))
        .expect("HTTP response should contain header/body separator");
    serde_json::from_str(body.trim()).unwrap_or_else(|e| {
        panic!("expected JSON body, got error {e}; body was:\n{body}");
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_tcp_curl_end_to_end_goat_supervisor() {
    let pool = ferryx_hub::storage::memory().await.expect("open db");
    let memory = ferryx_hub::sync::MemoryStore::in_memory()
        .await
        .expect("open memory store");
    let app = ferryx_hub::http::router(pool, memory, PathBuf::from("/nonexistent"))
        .layer(axum::middleware::from_fn(lease_scope));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tcp");
    let addr = listener.local_addr().expect("local addr");
    let base = format!("http://{addr}");

    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut transcript = String::new();
    let mut record = |label: &str, resp: &str| {
        transcript.push_str(&format!("=== {label} ===\n{resp}\n\n"));
    };

    // 1. Register BYO harness with local-only BYOK env var reference
    let harness_payload = serde_json::json!({
        "id": "e2e-byo-sh",
        "name": "E2E BYO Shell Harness",
        "kind": "custom",
        "command": "/bin/sh",
        "args": ["-c", "printf '%s\\n' \"$FERRYX_SUPERVISOR_SYSTEM_CONTEXT\"; cat"],
        "defaultModel": "byo-e2e-1",
        "byokProvider": "anthropic",
        "byokEnvVar": "FERRYX_E2E_BYOK_KEY",
        "permissionMode": "supervised"
    })
    .to_string();
    let r1 = run_curl(&[
        "-X",
        "POST",
        "-H",
        "content-type: application/json",
        "-d",
        &harness_payload,
        &format!("{base}/api/supervisor/harnesses"),
    ]);
    record("POST /api/supervisor/harnesses", &r1);
    assert!(r1.starts_with("HTTP/1.1 201"));

    // 2. Write local project-scoped memory
    let mem_payload = serde_json::json!({
        "scope": "project",
        "projectBinding": "repo:ferryx",
        "content": "Ferryx hub forbids clippy print_stdout in library crates",
        "originHostId": "mac-studio",
        "editedByUser": true
    })
    .to_string();
    let r2 = run_curl(&[
        "-X",
        "POST",
        "-H",
        "content-type: application/json",
        "-d",
        &mem_payload,
        &format!("{base}/api/sync/memories"),
    ]);
    record("POST /api/sync/memories", &r2);
    assert!(r2.starts_with("HTTP/1.1 201"));

    // 3. Merge remote all_projects memory from paired machine + verify secret blocking
    let merge_payload = serde_json::json!({
        "peerHostId": "linux-worker-1",
        "memories": [
            {
                "memoryId": "mem-remote-1",
                "scope": "all_projects",
                "projectBinding": null,
                "threadId": null,
                "content": "Always verify live HTTP endpoints with curl before opening PRs",
                "originHostId": "linux-worker-1",
                "editedByUser": true,
                "deleted": false,
                "revision": 5,
                "contentSha256": "",
                "updatedAt": "2026-12-16T09:00:00Z"
            },
            {
                "memoryId": "mem-remote-secret",
                "scope": "all_projects",
                "projectBinding": null,
                "threadId": null,
                "content": "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "originHostId": "linux-worker-1",
                "editedByUser": false,
                "deleted": false,
                "revision": 6,
                "contentSha256": "",
                "updatedAt": "2026-12-16T09:00:01Z"
            }
        ]
    })
    .to_string();
    let r3 = run_curl(&[
        "-X",
        "POST",
        "-H",
        "content-type: application/json",
        "-d",
        &merge_payload,
        &format!("{base}/api/sync/memories/merge"),
    ]);
    record("POST /api/sync/memories/merge", &r3);
    assert!(r3.starts_with("HTTP/1.1 200"));
    let merge_json = json_body(&r3);
    assert_eq!(merge_json["result"]["applied"], 1);
    assert_eq!(merge_json["result"]["rejectedSecrets"], 1);

    // 4. FTS5 search across merged memories
    let r4 = run_curl(&[&format!("{base}/api/sync/memories?q=curl")]);
    record("GET /api/sync/memories?q=curl", &r4);
    assert!(r4.starts_with("HTTP/1.1 200"));
    assert!(r4.contains("mem-remote-1"));

    // 5. Create supervisor chat thread
    let thread_payload = serde_json::json!({
        "title": "GOAT E2E Supervisor",
        "harnessId": "e2e-byo-sh",
        "projectBinding": "repo:ferryx",
        "hostId": "mac-studio"
    })
    .to_string();
    let r5 = run_curl(&[
        "-X",
        "POST",
        "-H",
        "content-type: application/json",
        "-d",
        &thread_payload,
        &format!("{base}/api/supervisor/chat/threads"),
    ]);
    record("POST /api/supervisor/chat/threads", &r5);
    assert!(r5.starts_with("HTTP/1.1 201"));
    let tid = json_body(&r5)["threadId"]
        .as_str()
        .expect("threadId")
        .to_owned();

    // 6. Send chat turn (exercises G1 BYO harness + G2 memory recall + RuntimeStamp + session sync)
    let turn_payload = serde_json::json!({
        "prompt": "Verify GOAT supervisor pipeline"
    })
    .to_string();
    let r6 = run_curl(&[
        "-X",
        "POST",
        "-H",
        "content-type: application/json",
        "-d",
        &turn_payload,
        &format!("{base}/api/supervisor/chat/threads/{tid}/turns"),
    ]);
    record("POST /api/supervisor/chat/threads/{id}/turns", &r6);
    assert!(r6.starts_with("HTTP/1.1 200"), "{r6}");
    let turn_json = json_body(&r6);
    let reply = turn_json["assistantTurn"]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(reply.contains("[SUPERVISOR_MEMORY_CONTEXT]"));
    assert!(reply.contains("clippy print_stdout"));
    assert!(reply.contains("Verify GOAT supervisor pipeline"));
    assert_eq!(turn_json["stamp"]["harnessId"], "e2e-byo-sh");
    assert_eq!(turn_json["stamp"]["byok"]["envVar"], "FERRYX_E2E_BYOK_KEY");

    // 7. Verify RuntimeStamps and synced session events via HTTP
    let r7 = run_curl(&[&format!(
        "{base}/api/supervisor/runtime-stamps?threadId={tid}"
    )]);
    record("GET /api/supervisor/runtime-stamps", &r7);
    assert!(r7.starts_with("HTTP/1.1 200"));
    assert!(r7.contains("e2e-byo-sh"));

    let r8 = run_curl(&[&format!("{base}/api/supervisor/chat/threads/{tid}/events")]);
    record("GET /api/supervisor/chat/threads/{id}/events", &r8);
    assert!(r8.starts_with("HTTP/1.1 200"));
    let evts = json_body(&r8)["events"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(evts.len(), 2);

    // 8. The standalone page is gone: GET /supervisor is 404.
    let r9 = run_curl(&[&format!("{base}/supervisor")]);
    record("GET /supervisor", &r9);
    assert!(r9.starts_with("HTTP/1.1 404"), "{r9}");

    // 9. Idempotent turns on the holder: one requestId runs the harness once, the stamp names the
    //    holder's machine id even though the request names another host.
    let holder_header = format!("{MACHINE_HEADER}: mach-e2e-holder");
    let r10 = run_curl(&[
        "-X",
        "POST",
        "-H",
        "content-type: application/json",
        "-H",
        &holder_header,
        "-d",
        &serde_json::json!({"title": "Idempotent", "harnessId": "e2e-byo-sh"}).to_string(),
        &format!("{base}/api/supervisor/chat/threads"),
    ]);
    record(
        "POST /api/supervisor/chat/threads (idempotency thread)",
        &r10,
    );
    assert!(r10.starts_with("HTTP/1.1 201"), "{r10}");
    let idem_tid = json_body(&r10)["threadId"]
        .as_str()
        .expect("threadId")
        .to_owned();
    let idem_payload = serde_json::json!({
        "prompt": "run me once",
        "requestId": "req-e2e-once",
        "hostId": "somewhere-else",
        "recallMemories": false
    })
    .to_string();
    let turns_url = format!("{base}/api/supervisor/chat/threads/{idem_tid}/turns");
    let send_once = || {
        run_curl(&[
            "-X",
            "POST",
            "-H",
            "content-type: application/json",
            "-H",
            &holder_header,
            "-d",
            &idem_payload,
            &turns_url,
        ])
    };
    let r11 = send_once();
    record("POST turns requestId=req-e2e-once (first)", &r11);
    assert!(r11.starts_with("HTTP/1.1 200"), "{r11}");
    let first = json_body(&r11);
    assert_eq!(first["status"], "completed");
    assert_eq!(first["replayed"], false);
    assert_eq!(first["requestId"], "req-e2e-once");
    assert_eq!(first["stamp"]["hostId"], "mach-e2e-holder");

    let r12 = send_once();
    record("POST turns requestId=req-e2e-once (repeat)", &r12);
    assert!(r12.starts_with("HTTP/1.1 200"), "{r12}");
    let second = json_body(&r12);
    assert_eq!(second["replayed"], true);
    assert_eq!(
        second["assistantTurn"]["turnId"],
        first["assistantTurn"]["turnId"]
    );
    assert_eq!(second["stamp"]["stampId"], first["stamp"]["stampId"]);

    let r13 = run_curl(&[&format!(
        "{base}/api/supervisor/runtime-stamps?threadId={idem_tid}"
    )]);
    record(
        "GET /api/supervisor/runtime-stamps (idempotency thread)",
        &r13,
    );
    assert!(r13.starts_with("HTTP/1.1 200"), "{r13}");
    let stamps = json_body(&r13)["runtimeStamps"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(stamps.len(), 1, "the harness ran once: {stamps:?}");

    // 10. A standby-scoped request is refused before it writes anything.
    let standby_header = format!("{STANDBY_HEADER}: 1");
    let r14 = run_curl(&[
        "-X",
        "POST",
        "-H",
        "content-type: application/json",
        "-H",
        &standby_header,
        "-d",
        &serde_json::json!({"prompt": "on standby", "requestId": "req-e2e-standby"}).to_string(),
        &turns_url,
    ]);
    record("POST turns on a standby", &r14);
    assert!(r14.starts_with("HTTP/1.1 409"), "{r14}");
    assert_eq!(json_body(&r14)["code"], "SUPERVISOR_STANDBY");

    let r15 = run_curl(&[&format!("{base}/api/supervisor/chat/threads/{idem_tid}")]);
    record("GET idempotency thread after the standby send", &r15);
    assert!(r15.starts_with("HTTP/1.1 200"), "{r15}");
    let turns = json_body(&r15)["turns"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(turns.len(), 2, "the standby send wrote no turn: {turns:?}");

    if let Ok(path) = std::env::var("FERRYX_E2E_EVIDENCE_PATH") {
        if !path.trim().is_empty() {
            std::fs::write(&path, &transcript).expect("write evidence transcript");
        }
    }

    server.abort();
}
