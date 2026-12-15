//! `POST /api/v1/workspace/worktree-file-read` on the real router over a private loopback
//! listener: a View phone reads inside a worktree root, and every escape, non-text file,
//! remote root and dead credential is refused with its exact status and code.
use crate::remote::{
    auth::{DeviceAccessScope, DevicePermission},
    backend::{RemoteSessionBackend, RemoteSessionDetails},
    server::create_remote_router,
    state::RemoteGatewayState,
};
use crate::terminal::{SessionAttachment, TerminalSignal};
use crate::worktree::{run_git, CreateWorktreeOptions, WorkspaceRegistry};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const ROUTE: &str = "/api/v1/workspace/worktree-file-read";

/// `local` runs in `root`; `remote` is the same session projected into an SSH workspace.
struct Sessions {
    root: PathBuf,
}

impl RemoteSessionBackend for Sessions {
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async { vec!["local".into(), "remote".into()] })
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        let root = self.root.clone();
        Box::pin(async move {
            let workspace_id = match session_id {
                "local" => "ws-local",
                "remote" => "ssh:build-box",
                _ => return Err("unknown session".into()),
            };
            Ok(RemoteSessionDetails {
                session_id: session_id.into(),
                workspace_id: Some(workspace_id.into()),
                worktree_label: None,
                worktree_path: Some(root),
                running: true,
                cols: 80,
                rows: 24,
            })
        })
    }
    fn attach_with_sequence<'a>(
        &'a self,
        _session_id: &'a str,
        _after_sequence: Option<u64>,
    ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
        Box::pin(async { Err("attach unsupported".into()) })
    }
    fn write_input<'a>(&'a self, _id: &'a str, _data: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn resize<'a>(&'a self, _id: &'a str, _c: u16, _r: u16) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn signal<'a>(&'a self, _id: &'a str, _s: TerminalSignal) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct Tree {
    dir: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
    registry: WorkspaceRegistry,
}

/// The session root holds `src/a.rs` (60 lines), a binary `logo.png` and an oversize log; a
/// sibling directory holds the secret every escape aims at; `ws1/feat` is a managed worktree.
fn tree() -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("session-root");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let source: String = (1..=60).map(|n| format!("fn line_{n}() {{}}\n")).collect();
    std::fs::write(root.join("src/a.rs"), source).unwrap();
    std::fs::write(root.join("logo.png"), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01").unwrap();
    let oversize = crate::ipc::file_preview_text::limits::TEXT_MAX_BYTES as usize + 1;
    std::fs::write(root.join("big.log"), vec![b'a'; oversize]).unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "secret\n").unwrap();

    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    run_git(&repo, &["init", "-q", "-b", "main"]).unwrap();
    run_git(&repo, &["config", "user.name", "File read fixture"]).unwrap();
    run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
    run_git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
    std::fs::write(repo.join("a.txt"), "base\n").unwrap();
    run_git(&repo, &["add", "a.txt"]).unwrap();
    run_git(&repo, &["commit", "-q", "-m", "base"]).unwrap();
    let registry = WorkspaceRegistry::new();
    registry.register("ws1", &repo).unwrap();
    let manager = registry.manager("ws1").unwrap();
    let path = manager.worktree_path_for("ws1", "feat").unwrap();
    manager
        .create_worktree(CreateWorktreeOptions::new("ws1", "feat", &path))
        .unwrap();
    Tree {
        dir,
        root,
        outside,
        registry,
    }
}

struct Fixture {
    tree: Tree,
    state: Arc<RemoteGatewayState>,
    base: String,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

async fn fixture() -> Fixture {
    let tree = crate::ipc::run_blocking(|| Ok(tree())).await.unwrap();
    let state = Arc::new(RemoteGatewayState::new_with_paths_backend(
        Arc::new(Sessions {
            root: tree.root.clone(),
        }),
        tree.registry.clone(),
        Some(tree.dir.path().join("gateway/config.json")),
        Some(tree.dir.path().join("gateway/auth.json")),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let router = create_remote_router(state.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    Fixture {
        tree,
        state,
        base,
        stop,
        task,
    }
}

impl Fixture {
    /// A phone paired with View permission; a View device is always mirror scope.
    fn view_phone(&self) -> (String, String) {
        let pin = self.state.auth_manager.create_pairing_code(DevicePermission::View);
        let (token, device) = self
            .state
            .auth_manager
            .exchange_pairing_code(&pin, "phone")
            .unwrap();
        assert_eq!(device.access_scope, DeviceAccessScope::Mirror);
        (token, device.id)
    }

    async fn post(&self, route: &str, token: &str, body: Value) -> (u16, Option<String>, Value) {
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap()
            .post(format!("{}{route}", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let cache = response
            .headers()
            .get("cache-control")
            .map(|value| value.to_str().unwrap().to_string());
        let text = response.text().await.unwrap();
        (status, cache, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn read(&self, body: Value) -> (u16, Value) {
        let (token, _) = self.view_phone();
        let (status, _, body) = self.post(ROUTE, &token, body).await;
        (status, body)
    }

    async fn refused(&self, body: Value, status: u16, code: &str) {
        let (actual, response) = self.read(body.clone()).await;
        assert_eq!(actual, status, "{body} -> {response}");
        assert_eq!(response["error"]["code"], code, "{body} -> {response}");
    }

    async fn close(self) {
        let _ = self.stop.send(());
        self.task.await.unwrap();
        crate::ipc::run_blocking(move || {
            self.tree.dir.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }
}

fn host_path(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

#[tokio::test]
async fn a_view_phone_reads_a_session_file_by_its_relative_path_without_a_host_prefix() {
    let fixture = fixture().await;
    let (token, _) = fixture.view_phone();
    let (status, cache, body) = fixture
        .post(ROUTE, &token, json!({ "sessionId": "local", "path": "src/a.rs", "line": 42 }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert_eq!(body["relPath"], "src/a.rs");
    assert_eq!(body["language"], "rs");
    assert_eq!(body["truncated"], false);
    assert_eq!(body["line"], 42);
    assert_eq!(body["text"].as_str().unwrap().lines().nth(41), Some("fn line_42() {}"));
    let wire = body.to_string();
    for host in [
        host_path(fixture.tree.dir.path()),
        host_path(&std::fs::canonicalize(fixture.tree.dir.path()).unwrap()),
    ] {
        assert!(!wire.contains(&host), "the answer leaks the host path {host}: {wire}");
    }
    fixture.close().await;
}

#[tokio::test]
async fn an_absolute_path_inside_the_root_answers_root_relative() {
    let fixture = fixture().await;
    let inside = host_path(&fixture.tree.root.join("src").join("a.rs"));
    let (status, body) = fixture.read(json!({ "sessionId": "local", "path": inside })).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["relPath"], "src/a.rs");
    fixture.close().await;
}

#[tokio::test]
async fn a_managed_worktree_is_addressed_by_workspace_and_slug() {
    let fixture = fixture().await;
    let (status, body) = fixture.read(json!({ "worktreeId": "ws1/feat", "path": "a.txt" })).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!((body["relPath"].as_str(), body["text"].as_str()), (Some("a.txt"), Some("base\n")));
    fixture
        .refused(json!({ "worktreeId": "ws1/missing", "path": "a.txt" }), 404, "WORKTREE_NOT_FOUND")
        .await;
    fixture.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_to_etc_passwd_is_outside_the_worktree() {
    let fixture = fixture().await;
    std::os::unix::fs::symlink("/etc/passwd", fixture.tree.root.join("passwd")).unwrap();
    fixture
        .refused(json!({ "sessionId": "local", "path": "passwd" }), 403, "FILE_OUTSIDE_WORKTREE")
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn a_parent_escape_is_outside_the_worktree() {
    let fixture = fixture().await;
    fixture
        .refused(json!({ "sessionId": "local", "path": "../../x" }), 403, "FILE_OUTSIDE_WORKTREE")
        .await;
    fixture
        .refused(
            json!({ "sessionId": "local", "path": "src/../../outside/secret.txt" }),
            403,
            "FILE_OUTSIDE_WORKTREE",
        )
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn an_absolute_path_outside_the_root_is_outside_the_worktree() {
    let fixture = fixture().await;
    let secret = host_path(&fixture.tree.outside.join("secret.txt"));
    fixture
        .refused(json!({ "sessionId": "local", "path": secret }), 403, "FILE_OUTSIDE_WORKTREE")
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn a_binary_file_is_refused() {
    let fixture = fixture().await;
    fixture
        .refused(json!({ "sessionId": "local", "path": "logo.png" }), 415, "FILE_BINARY")
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn a_file_past_the_text_bound_is_refused_not_truncated() {
    let fixture = fixture().await;
    fixture
        .refused(json!({ "sessionId": "local", "path": "big.log" }), 413, "FILE_TOO_LARGE")
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn a_missing_file_or_a_directory_is_not_found() {
    let fixture = fixture().await;
    for path in ["src/missing.rs", "src"] {
        fixture
            .refused(json!({ "sessionId": "local", "path": path }), 404, "FILE_NOT_FOUND")
            .await;
    }
    fixture.close().await;
}

#[tokio::test]
async fn ssh_roots_unknown_sessions_and_ambiguous_targets_are_refused() {
    let fixture = fixture().await;
    fixture
        .refused(json!({ "sessionId": "remote", "path": "src/a.rs" }), 400, "UNSUPPORTED_REMOTE_FILE")
        .await;
    fixture
        .refused(
            json!({ "worktreeId": "ssh:build-box/feat", "path": "a.txt" }),
            400,
            "UNSUPPORTED_REMOTE_FILE",
        )
        .await;
    fixture
        .refused(json!({ "sessionId": "gone", "path": "src/a.rs" }), 404, "SESSION_NOT_FOUND")
        .await;
    for body in [
        json!({ "path": "src/a.rs" }),
        json!({ "sessionId": "local", "worktreeId": "ws1/feat", "path": "src/a.rs" }),
        json!({ "worktreeId": "no-slug", "path": "a.txt" }),
        json!({ "sessionId": "local", "path": "" }),
    ] {
        fixture.refused(body, 400, "INVALID_REQUEST").await;
    }
    fixture.close().await;
}

#[tokio::test]
async fn a_revoked_token_is_unauthorized() {
    let fixture = fixture().await;
    let (token, device) = fixture.view_phone();
    fixture.state.auth_manager.revoke_device(&device).unwrap();
    let (status, _, body) = fixture
        .post(ROUTE, &token, json!({ "sessionId": "local", "path": "src/a.rs" }))
        .await;
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");
    fixture.close().await;
}

/// Opening this route to phones must not open the machine-scoped host file read to them.
#[tokio::test]
async fn the_machine_file_read_still_refuses_a_view_phone() {
    let fixture = fixture().await;
    let (token, _) = fixture.view_phone();
    let (status, _, body) = fixture
        .post(
            "/api/v1/workspace/file-read",
            &token,
            json!({
                "requestId": "3941b9de-b16d-4d9a-ae0a-118f90fd91f4",
                "sessionId": "local",
                "path": host_path(&fixture.tree.root.join("src").join("a.rs")),
                "offset": 0,
                "length": 16,
            }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "MACHINE_ACCESS_REQUIRED");
    fixture.close().await;
}
