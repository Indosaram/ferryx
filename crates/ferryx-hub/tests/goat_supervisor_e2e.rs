//! End-to-end live TCP HTTP verification for the GOAT-inspired supervisor backbone:
//! G1 (BYO harness registration) + G2 (multi-machine FTS5 memory & session sync)
//! + G3 (Supervisor Chat threads; the old chat turn route and the standalone `GET /supervisor`
//! page are removed, a harness chat is an agent pane now).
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

    // 6. The thread stays readable, and the old chat turn route is gone with the chat turns
    //    (todo 23 of the supervisor pane session plan, commit eef239373): a chat with a harness
    //    is an agent pane now, whose turns the pane suites cover. Older apps and peers get
    //    `CHAT_TURN_RETIRED` on their own routes; this router no longer has the turn route.
    let r6 = run_curl(&[&format!("{base}/api/supervisor/chat/threads/{tid}")]);
    record("GET /api/supervisor/chat/threads/{id}", &r6);
    assert!(r6.starts_with("HTTP/1.1 200"), "{r6}");
    let r7 = run_curl(&[
        "-X",
        "POST",
        "-H",
        "content-type: application/json",
        "-d",
        &serde_json::json!({ "prompt": "Verify GOAT supervisor pipeline" }).to_string(),
        &format!("{base}/api/supervisor/chat/threads/{tid}/turns"),
    ]);
    record("POST /api/supervisor/chat/threads/{id}/turns", &r7);
    assert!(r7.starts_with("HTTP/1.1 404"), "{r7}");

    // 7. The standalone page is gone: GET /supervisor is 404.
    let r9 = run_curl(&[&format!("{base}/supervisor")]);
    record("GET /supervisor", &r9);
    assert!(r9.starts_with("HTTP/1.1 404"), "{r9}");

    if let Ok(path) = std::env::var("FERRYX_E2E_EVIDENCE_PATH") {
        if !path.trim().is_empty() {
            std::fs::write(&path, &transcript).expect("write evidence transcript");
        }
    }

    server.abort();
}
