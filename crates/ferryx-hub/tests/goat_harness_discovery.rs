//! Lane 3: local harness discovery finds BYO harness CLIs on `PATH` without running them and
//! reports BYOK readiness as an env var name plus `configured`, never the value.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferryx_hub::harness::{discover_local_harnesses, HarnessKind};
use tower::ServiceExt;

const SENTINEL: &str = "sk-ant-api03-FERRYX-DISCOVERY-SENTINEL-0123456789abcdef";

fn fake_cli(dir: &Path, name: &str) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
    #[cfg(not(unix))]
    {
        let path = dir.join(format!("{name}.cmd"));
        std::fs::write(&path, "@exit /b 1\r\n").unwrap();
        path
    }
}

async fn get_body(app: axum::Router, uri: &str) -> (StatusCode, String) {
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("host", "127.0.0.1:7777")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 256)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// Windows paths are case-insensitive: discovery appends the PATHEXT suffix as written (`.CMD`),
/// which names the same file as the `.cmd` the fake CLI was written as.
fn assert_resolved_to(resolved: Option<&str>, expected: &Path) {
    let resolved = resolved.expect("the CLI resolved on PATH");
    let expected = expected.to_string_lossy();
    if cfg!(windows) {
        assert!(
            resolved.eq_ignore_ascii_case(&expected),
            "{resolved} != {expected}"
        );
    } else {
        assert_eq!(resolved, expected);
    }
}

/// One test owns this binary's process environment (`PATH`, BYOK vars, machine id).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_finds_path_clis_and_never_reveals_byok_values() {
    let bin = std::env::temp_dir().join(format!("ferryx-goat-discovery-{}", uuid_suffix()));
    std::fs::create_dir_all(&bin).unwrap();
    let claude = fake_cli(&bin, "claude");
    let cursor = fake_cli(&bin, "cursor-agent");

    std::env::set_var("PATH", &bin);
    #[cfg(windows)]
    std::env::set_var("PATHEXT", ".COM;.EXE;.BAT;.CMD");
    std::env::set_var("ANTHROPIC_API_KEY", SENTINEL);
    std::env::remove_var("OPENAI_API_KEY");
    std::env::remove_var("CURSOR_API_KEY");
    ferryx_hub::supervisor_chat::ops::install_machine_id(Some("machine-under-test".into()));

    let found = discover_local_harnesses();
    let kinds: Vec<_> = found.iter().map(|h| h.kind).collect();
    assert_eq!(
        kinds,
        vec![
            HarnessKind::ClaudeCode,
            HarnessKind::Codex,
            HarnessKind::OpenCode,
            HarnessKind::Cursor,
            HarnessKind::Mhc,
        ]
    );
    let by_kind = |kind| found.iter().find(|h| h.kind == kind).unwrap();
    let claude_row = by_kind(HarnessKind::ClaudeCode);
    assert!(claude_row.available);
    assert_eq!(claude_row.command, "claude");
    assert_resolved_to(claude_row.resolved_path.as_deref(), &claude);
    let claude_byok = claude_row.byok.as_ref().unwrap();
    assert_eq!(claude_byok.env_var.as_deref(), Some("ANTHROPIC_API_KEY"));
    assert!(claude_byok.configured);

    let cursor_row = by_kind(HarnessKind::Cursor);
    assert!(cursor_row.available);
    assert_eq!(cursor_row.command, "cursor-agent");
    assert_resolved_to(cursor_row.resolved_path.as_deref(), &cursor);
    assert_eq!(
        cursor_row
            .byok
            .as_ref()
            .map(|b| (b.env_var.as_deref(), b.configured)),
        Some((Some("CURSOR_API_KEY"), false))
    );

    let codex_row = by_kind(HarnessKind::Codex);
    assert!(!codex_row.available);
    assert_eq!(codex_row.resolved_path, None);
    assert_eq!(by_kind(HarnessKind::OpenCode).byok, None);
    assert_eq!(by_kind(HarnessKind::Mhc).byok, None);

    let pool = ferryx_hub::storage::memory().await.unwrap();
    let memory = ferryx_hub::sync::MemoryStore::in_memory().await.unwrap();
    let app = ferryx_hub::http::router(pool.clone(), memory, PathBuf::from("/nonexistent"));

    let (status, body) = get_body(app.clone(), "/api/supervisor/harnesses/discover").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body.contains(SENTINEL),
        "discovery body leaked the BYOK value"
    );
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["machineId"], "machine-under-test");
    let candidates = json["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 5);
    assert_eq!(candidates[0]["kind"], "claude_code");
    assert_eq!(candidates[0]["suggestedId"], "claude-code");
    assert_eq!(candidates[0]["available"], true);
    assert_eq!(candidates[0]["byok"]["envVar"], "ANTHROPIC_API_KEY");
    assert_eq!(candidates[0]["byok"]["configured"], true);
    assert!(candidates[0]["defaultArgs"].is_array());
    assert_eq!(candidates[2]["byok"], serde_json::Value::Null);

    let profile = ferryx_hub::harness::HarnessUpsert {
        id: Some(claude_row.suggested_id.clone()),
        name: claude_row.display_name.clone(),
        kind: claude_row.kind,
        command: claude_row.command.clone(),
        args: claude_row.default_args.clone(),
        default_model: None,
        byok_provider: claude_byok.provider.clone(),
        byok_env_var: claude_byok.env_var.clone(),
        permission_mode: Default::default(),
        enabled: true,
    };
    ferryx_hub::harness::upsert_harness(&pool, profile)
        .await
        .unwrap();
    let (status, body) = get_body(app, "/api/supervisor/harnesses").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body.contains(SENTINEL),
        "harness list leaked the BYOK value"
    );
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["harnesses"][0]["available"], true);
    assert_eq!(json["harnesses"][0]["byok"]["configured"], true);

    ferryx_hub::supervisor_chat::ops::install_machine_id(None);
    let _ = std::fs::remove_dir_all(&bin);
}

fn uuid_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}
