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

/// `local` and `shared` run in `root`; `remote` is the same session projected into an SSH
/// workspace; `feat` runs in the managed worktree `ws1/feat`; `stray` belongs to `ws-local`
/// but its agent has moved to a directory outside it; `machine` and `machine-stray` belong to
/// the workspace named in `machine_workspace`, which only the daemon's machine catalog knows.
struct Sessions {
    root: PathBuf,
    worktree: PathBuf,
    outside: PathBuf,
    machine_workspace: Arc<parking_lot::Mutex<Option<String>>>,
    live_cwd: Arc<parking_lot::Mutex<Option<PathBuf>>>,
    hub: Arc<crate::terminal::TerminalOutputHub>,
}

impl RemoteSessionBackend for Sessions {
    fn grid_hub(&self, _session_id: &str) -> Option<Arc<crate::terminal::TerminalOutputHub>> {
        Some(Arc::clone(&self.hub))
    }
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async {
            vec![
                "local".into(),
                "remote".into(),
                "feat".into(),
                "stray".into(),
            ]
        })
    }
    fn live_cwd<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Option<PathBuf>> {
        let cwd = (session_id == "local")
            .then(|| self.live_cwd.lock().clone())
            .flatten();
        Box::pin(async move { cwd })
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        let (root, worktree, outside) = (
            self.root.clone(),
            self.worktree.clone(),
            self.outside.clone(),
        );
        let machine_workspace = self.machine_workspace.lock().clone();
        Box::pin(async move {
            let (workspace_id, root) = match session_id {
                "local" | "shared" => ("ws-local".to_string(), root),
                "remote" => ("ssh:build-box".to_string(), root),
                "feat" => ("ws1".to_string(), worktree),
                "stray" => ("ws-local".to_string(), outside),
                "machine" => (machine_workspace.ok_or("unknown session")?, root),
                "machine-stray" => (machine_workspace.ok_or("unknown session")?, outside),
                _ => return Err("unknown session".into()),
            };
            Ok(RemoteSessionDetails {
                session_id: session_id.into(),
                workspace_id: Some(workspace_id),
                worktree_label: None,
                worktree_path: Some(root),
                running: true,
                cols: 80,
                rows: 24,
                hub_owned: false,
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
    fn write_input<'a>(
        &'a self,
        _id: &'a str,
        _data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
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
    worktree: PathBuf,
    registry: WorkspaceRegistry,
}

/// The session root holds `src/a.rs` (60 lines), a binary `logo.png` and an oversize log; a
/// sibling directory holds the secret every escape aims at; `ws1/feat` and `ws1/bare` are
/// managed worktrees, and only `ws1/feat` has a session running in it.
fn tree() -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("session-root");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let source: String = (1..=60).map(|n| format!("fn line_{n}() {{}}\n")).collect();
    std::fs::write(root.join("src/a.rs"), source).unwrap();
    std::fs::write(
        root.join("logo.png"),
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01",
    )
    .unwrap();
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
    registry.register("ws-local", &root).unwrap();
    registry.register("ws1", &repo).unwrap();
    let manager = registry.manager("ws1").unwrap();
    let path = manager.worktree_path_for("ws1", "feat").unwrap();
    manager
        .create_worktree(CreateWorktreeOptions::new("ws1", "feat", &path))
        .unwrap();
    let bare = manager.worktree_path_for("ws1", "bare").unwrap();
    manager
        .create_worktree(CreateWorktreeOptions::new("ws1", "bare", &bare))
        .unwrap();
    Tree {
        dir,
        root,
        outside,
        worktree: path,
        registry,
    }
}

struct Fixture {
    hub: Arc<crate::terminal::TerminalOutputHub>,
    tree: Tree,
    machine_workspace: Arc<parking_lot::Mutex<Option<String>>>,
    live_cwd: Arc<parking_lot::Mutex<Option<PathBuf>>>,
    daemon: Option<(tempfile::TempDir, crate::daemon::server::DaemonServer)>,
    state: Arc<RemoteGatewayState>,
    base: String,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

async fn fixture() -> Fixture {
    fixture_with(None).await
}

/// The same gateway with a daemon's machine services grafted in, so session ownership is real.
async fn fixture_with_machine_services() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let daemon = ferryx_foundation::blocking::run_blocking(move || {
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(dir.path().join("config")),
            Some(dir.path().join("auth")),
        );
        Ok((dir, daemon))
    })
    .await
    .unwrap();
    fixture_with(Some(daemon)).await
}

async fn fixture_with(
    daemon: Option<(tempfile::TempDir, crate::daemon::server::DaemonServer)>,
) -> Fixture {
    let tree = ferryx_foundation::blocking::run_blocking(|| Ok(tree()))
        .await
        .unwrap();
    let machine_workspace = Arc::new(parking_lot::Mutex::new(None));
    let live_cwd = Arc::new(parking_lot::Mutex::new(None));
    let hub = Arc::new(crate::terminal::TerminalOutputHub::default());
    let mut state = Arc::new(RemoteGatewayState::new_with_paths_backend(
        Arc::new(Sessions {
            root: tree.root.clone(),
            worktree: tree.worktree.clone(),
            outside: tree.outside.clone(),
            machine_workspace: Arc::clone(&machine_workspace),
            live_cwd: Arc::clone(&live_cwd),
            hub: Arc::clone(&hub),
        }),
        tree.registry.clone(),
        Some(tree.dir.path().join("gateway/config.json")),
        Some(tree.dir.path().join("gateway/auth.json")),
    ));
    if let Some((_, daemon)) = &daemon {
        Arc::get_mut(&mut state)
            .expect("unpublished gateway")
            .machine_services = daemon.remote_state().machine_services.clone();
    }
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
        machine_workspace,
        live_cwd,
        hub,
        daemon,
        state,
        base,
        stop,
        task,
    }
}

impl Fixture {
    /// A phone paired with View permission; a View device is always mirror scope.
    fn view_phone(&self) -> (String, String) {
        let pin = self
            .state
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::View);
        let (token, device) = self
            .state
            .auth_manager
            .exchange_pairing_code(&pin, "phone")
            .unwrap();
        self.state
            .approve_device_grant(&device.id, Vec::new(), Vec::new())
            .expect("grant the fixture device");
        assert_eq!(device.access_scope, DeviceAccessScope::Mirror);
        (token, device.id)
    }

    /// A phone paired with Control permission at the default mirror scope.
    fn control_phone(&self) -> String {
        let pin = self
            .state
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::Control);
        let (token, device) = self
            .state
            .auth_manager
            .exchange_pairing_code(&pin, "control phone")
            .unwrap();
        self.state
            .approve_device_grant(&device.id, Vec::new(), Vec::new())
            .expect("grant the fixture device");
        assert_eq!(device.access_scope, DeviceAccessScope::Mirror);
        token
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
        (
            status,
            cache,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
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
        let daemon_dir = self.daemon.map(|(dir, daemon)| {
            drop(daemon);
            dir
        });
        ferryx_foundation::blocking::run_blocking(move || {
            if let Some(dir) = daemon_dir {
                dir.close().unwrap();
            }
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
        .post(
            ROUTE,
            &token,
            json!({ "sessionId": "local", "path": "src/a.rs", "line": 42 }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert_eq!(body["relPath"], "src/a.rs");
    assert_eq!(body["language"], "rs");
    assert_eq!(body["truncated"], false);
    assert_eq!(body["line"], 42);
    assert_eq!(
        body["text"].as_str().unwrap().lines().nth(41),
        Some("fn line_42() {}")
    );
    let wire = body.to_string();
    for host in [
        host_path(fixture.tree.dir.path()),
        host_path(&std::fs::canonicalize(fixture.tree.dir.path()).unwrap()),
    ] {
        assert!(
            !wire.contains(&host),
            "the answer leaks the host path {host}: {wire}"
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn an_absolute_path_inside_the_root_answers_root_relative() {
    let fixture = fixture().await;
    let inside = host_path(&fixture.tree.root.join("src").join("a.rs"));
    let (status, body) = fixture
        .read(json!({ "sessionId": "local", "path": inside }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["relPath"], "src/a.rs");
    fixture.close().await;
}

#[tokio::test]
async fn a_managed_worktree_is_addressed_by_workspace_and_slug() {
    let fixture = fixture().await;
    let (status, body) = fixture
        .read(json!({ "worktreeId": "ws1/feat", "path": "a.txt" }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        (
            body["relPath"].as_str(),
            body["text"].as_str().map(|s| s.replace("\r\n", "\n"))
        ),
        (Some("a.txt"), Some("base\n".to_string()))
    );
    let control = fixture.control_phone();
    let (status, _, body) = fixture
        .post(
            ROUTE,
            &control,
            json!({ "worktreeId": "ws1/missing", "path": "a.txt" }),
        )
        .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "WORKTREE_NOT_FOUND");
    fixture.close().await;
}

/// A View Mirror phone reads a worktree root only through a mirror-exposed session running in
/// it: a worktree with no session, one whose only session is machine-only, and a missing one
/// all answer like an unknown session, while a Control Mirror phone still reads the worktree.
#[tokio::test]
async fn a_mirror_view_phone_cannot_read_a_worktree_it_has_no_visible_session_in() {
    // Every refusal carries its own `requestId`; everything else must match the unknown-session
    // answer exactly.
    fn refusal(body: &Value) -> Value {
        let mut error = body["error"].clone();
        if let Some(fields) = error.as_object_mut() {
            fields.remove("requestId");
        }
        error
    }
    let fixture = fixture_with_machine_services().await;
    let (_, unknown) = fixture
        .read(json!({ "sessionId": "gone", "path": "a.txt" }))
        .await;
    let unknown = refusal(&unknown);
    assert_eq!(unknown["code"], "SESSION_NOT_FOUND", "{unknown}");
    for worktree in ["ws1/bare", "ws1/missing"] {
        let (status, body) = fixture
            .read(json!({ "worktreeId": worktree, "path": "a.txt" }))
            .await;
        assert_eq!(status, 404, "{worktree} -> {body}");
        assert_eq!(refusal(&body), unknown, "{worktree} -> {body}");
    }
    let (status, body) = fixture
        .read(json!({ "worktreeId": "ws1/feat", "path": "a.txt" }))
        .await;
    assert_eq!(status, 200, "{body}");
    own_session(&fixture.state, "feat").await;
    let (status, body) = fixture
        .read(json!({ "worktreeId": "ws1/feat", "path": "a.txt" }))
        .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(refusal(&body), unknown, "{body}");
    let control = fixture.control_phone();
    for worktree in ["ws1/feat", "ws1/bare"] {
        let (status, _, body) = fixture
            .post(
                ROUTE,
                &control,
                json!({ "worktreeId": worktree, "path": "a.txt" }),
            )
            .await;
        assert_eq!(status, 200, "{worktree} -> {body}");
        assert_eq!(
            body["text"].as_str().map(|s| s.replace("\r\n", "\n")),
            Some("base\n".to_string())
        );
    }
    fixture.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_to_etc_passwd_is_outside_the_worktree() {
    let fixture = fixture().await;
    std::os::unix::fs::symlink("/etc/passwd", fixture.tree.root.join("passwd")).unwrap();
    fixture
        .refused(
            json!({ "sessionId": "local", "path": "passwd" }),
            403,
            "FILE_OUTSIDE_WORKTREE",
        )
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn a_parent_escape_is_outside_the_worktree() {
    let fixture = fixture().await;
    fixture
        .refused(
            json!({ "sessionId": "local", "path": "../../x" }),
            403,
            "FILE_OUTSIDE_WORKTREE",
        )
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
        .refused(
            json!({ "sessionId": "local", "path": secret }),
            403,
            "FILE_OUTSIDE_WORKTREE",
        )
        .await;
    fixture.close().await;
}

/// A session whose bound cwd has left its workspace (an agent that `cd`ed to `$HOME`) has no
/// jail: even a file directly in that cwd is refused, never served from outside the workspace.
#[tokio::test]
async fn a_session_whose_cwd_left_its_workspace_has_no_root() {
    let fixture = fixture().await;
    for path in ["secret.txt", "../outside/secret.txt"] {
        fixture
            .refused(
                json!({ "sessionId": "stray", "path": path }),
                404,
                "WORKTREE_NOT_FOUND",
            )
            .await;
    }
    fixture.close().await;
}

/// The chat's file search follows the agent's folder for a Control device only; a View device is
/// held to the session's registered workspace.
#[tokio::test]
async fn a_view_phone_cannot_search_file_names_outside_the_workspace() {
    let fixture = fixture().await;
    let (view, _) = fixture.view_phone();
    let control = fixture.control_phone();
    for (session, token, expected) in [
        ("stray", &view, json!([])),
        ("stray", &control, json!(["secret.txt"])),
        ("local", &view, json!(["big.log", "logo.png", "src/a.rs"])),
    ] {
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap()
            .get(format!(
                "{}/api/v1/reference-chat/{session}/workspace-files",
                fixture.base
            ))
            .query(&[
                ("ownerId", fixture.state.reference_owner_id.as_str()),
                ("epoch", "0"),
            ])
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200, "{session}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["files"], expected, "{session}");
    }
    fixture.close().await;
}

/// A daemon with no desktop app knows its workspaces only from the machine catalog: a session
/// in a workspace `register_machine` added reads inside it, and still has no root once its cwd
/// leaves it.
#[tokio::test]
async fn a_machine_catalog_workspace_jails_its_session_reads() {
    let fixture = fixture_with_machine_services().await;
    let workspaces = Arc::clone(&fixture.state.machine_services.as_ref().unwrap().workspaces);
    // The session root becomes the machine workspace's own root.
    let root = host_path(&fixture.tree.root);
    let workspace_id = ferryx_foundation::blocking::run_blocking(move || {
        Ok(workspaces.register_machine(&root).unwrap())
    })
    .await
    .unwrap();
    assert!(
        fixture
            .state
            .workspace_registry
            .manager(&workspace_id)
            .is_err(),
        "the workspace must come from the machine catalog, not the mirror registry"
    );
    *fixture.machine_workspace.lock() = Some(workspace_id);
    let (status, body) = fixture
        .read(json!({ "sessionId": "machine", "path": "src/a.rs" }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["relPath"], "src/a.rs");
    fixture
        .refused(
            json!({ "sessionId": "machine-stray", "path": "secret.txt" }),
            404,
            "WORKTREE_NOT_FOUND",
        )
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn a_binary_file_is_refused() {
    let fixture = fixture().await;
    fixture
        .refused(
            json!({ "sessionId": "local", "path": "logo.png" }),
            415,
            "FILE_BINARY",
        )
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn a_file_past_the_text_bound_is_refused_not_truncated() {
    let fixture = fixture().await;
    fixture
        .refused(
            json!({ "sessionId": "local", "path": "big.log" }),
            413,
            "FILE_TOO_LARGE",
        )
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn a_missing_file_or_a_directory_is_not_found() {
    let fixture = fixture().await;
    for path in ["src/missing.rs", "src"] {
        fixture
            .refused(
                json!({ "sessionId": "local", "path": path }),
                404,
                "FILE_NOT_FOUND",
            )
            .await;
    }
    fixture.close().await;
}

#[tokio::test]
async fn ssh_roots_unknown_sessions_and_ambiguous_targets_are_refused() {
    let fixture = fixture().await;
    fixture
        .refused(
            json!({ "sessionId": "remote", "path": "src/a.rs" }),
            400,
            "UNSUPPORTED_REMOTE_FILE",
        )
        .await;
    fixture
        .refused(
            json!({ "worktreeId": "ssh:build-box/feat", "path": "a.txt" }),
            400,
            "UNSUPPORTED_REMOTE_FILE",
        )
        .await;
    fixture
        .refused(
            json!({ "sessionId": "gone", "path": "src/a.rs" }),
            404,
            "SESSION_NOT_FOUND",
        )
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
        .post(
            ROUTE,
            &token,
            json!({ "sessionId": "local", "path": "src/a.rs" }),
        )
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

/// Journals `id` as created by a machine client, which makes it machine-only.
async fn own_session(state: &Arc<RemoteGatewayState>, id: &str) {
    let services = state.machine_services.as_ref().unwrap().clone();
    let resource = serde_json::to_string(&crate::remote::machine_protocol::RemoteTerminalTarget {
        machine_id: "machine".into(),
        daemon_epoch: crate::scoped_contracts::Epoch(1),
        session_id: id.into(),
    })
    .unwrap();
    let journal = services.clone();
    let request = format!("req-{id}");
    ferryx_foundation::blocking::run_blocking(move || {
        journal
            .workspaces
            .journal
            .begin("device", &request, "createSession", "digest", &resource)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .unwrap();
    assert_eq!(services.sessions.machine_only_async(id).await, Ok(true));
    assert_eq!(
        services.sessions.machine_only_async("shared").await,
        Ok(false)
    );
}

/// A Mirror phone gets the unknown-session answer for a machine-only session, so the route
/// cannot be used to learn that the session exists; a machine device still reads it.
#[tokio::test]
async fn a_machine_only_session_reads_as_unknown_to_a_mirror_phone() {
    let fixture = fixture_with_machine_services().await;
    own_session(&fixture.state, "local").await;
    let (hidden_status, hidden) = fixture
        .read(json!({ "sessionId": "local", "path": "src/a.rs" }))
        .await;
    let (unknown_status, unknown) = fixture
        .read(json!({ "sessionId": "gone", "path": "src/a.rs" }))
        .await;
    assert_eq!(
        (hidden_status, unknown_status),
        (404, 404),
        "{hidden} / {unknown}"
    );
    assert_eq!(hidden["error"]["code"], "SESSION_NOT_FOUND");
    assert_eq!(hidden["error"]["code"], unknown["error"]["code"]);
    assert_eq!(hidden["error"]["message"], unknown["error"]["message"]);
    let (status, body) = fixture
        .read(json!({ "sessionId": "shared", "path": "src/a.rs" }))
        .await;
    assert_eq!(status, 200, "{body}");
    let pin = fixture
        .state
        .auth_manager
        .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
        .unwrap();
    let (machine, _) = fixture
        .state
        .auth_manager
        .exchange_pairing_code(&pin, "desk")
        .unwrap();
    let (status, _, body) = fixture
        .post(
            ROUTE,
            &machine,
            json!({ "sessionId": "local", "path": "src/a.rs" }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    fixture.close().await;
}

#[test]
fn a_descriptor_that_resolved_outside_the_root_is_refused() {
    use crate::remote::worktree_file_read::{ensure_opened_inside, WorktreeFileReadError};
    let root = std::env::temp_dir().join("wfr-root");
    let swapped = std::env::temp_dir().join("wfr-elsewhere").join("a.rs");
    assert_eq!(
        ensure_opened_inside(Some(&swapped), &root),
        Err(WorktreeFileReadError::OutsideWorktree)
    );
    let sibling_with_root_prefix = std::env::temp_dir().join("wfr-root-sibling").join("a.rs");
    assert_eq!(
        ensure_opened_inside(Some(&sibling_with_root_prefix), &root),
        Err(WorktreeFileReadError::OutsideWorktree)
    );
    assert_eq!(
        ensure_opened_inside(None, &root),
        Err(WorktreeFileReadError::OutsideWorktree)
    );
    assert_eq!(
        ensure_opened_inside(Some(&root.join("src/a.rs")), &root),
        Ok(())
    );
}

#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    windows
))]
#[test]
fn the_kernel_path_of_an_opened_file_is_its_canonical_path() {
    use crate::remote::worktree_file_read::{ensure_opened_inside, opened_path};
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("a.rs");
    std::fs::write(&file_path, "fn a() {}\n").unwrap();
    let file = std::fs::File::open(&file_path).unwrap();
    let opened = opened_path(&file).expect("this target reports descriptor paths");
    let root = std::fs::canonicalize(dir.path()).unwrap();
    assert_eq!(
        ensure_opened_inside(Some(&opened), &root),
        Ok(()),
        "{opened:?} vs {root:?}"
    );
    assert_eq!(opened.file_name(), file_path.file_name());
}

#[tokio::test]
async fn a_session_relative_path_falls_back_to_live_cwd_inside_the_jail_only() {
    let fixture = fixture().await;
    let nested = fixture.tree.root.join("ui").join("src");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("App.tsx"), "export const App = () => null;\n").unwrap();

    // Without live_cwd, `App.tsx` is not at the session root.
    fixture
        .refused(
            json!({ "sessionId": "local", "path": "App.tsx" }),
            404,
            "FILE_NOT_FOUND",
        )
        .await;

    // Shell cd'd into `ui/src`: relative `App.tsx` and `../../src/a.rs` both resolve inside root.
    *fixture.live_cwd.lock() = Some(nested);
    let (status, body) = fixture
        .read(json!({ "sessionId": "local", "path": "App.tsx", "line": 1 }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["relPath"], "ui/src/App.tsx");
    assert_eq!(body["language"], "tsx");

    let (status, body) = fixture
        .read(json!({ "sessionId": "local", "path": "../../src/a.rs", "line": 5 }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["relPath"], "src/a.rs");
    assert_eq!(body["line"], 5);

    // Escaping past the session root from live_cwd is still refused.
    fixture
        .refused(
            json!({ "sessionId": "local", "path": "../../../outside/secret.txt" }),
            403,
            "FILE_OUTSIDE_WORKTREE",
        )
        .await;

    // A live_cwd that left the workspace is ignored completely (no leak of files in `outside`).
    *fixture.live_cwd.lock() = Some(fixture.tree.outside.clone());
    fixture
        .refused(
            json!({ "sessionId": "local", "path": "secret.txt" }),
            404,
            "FILE_NOT_FOUND",
        )
        .await;
    fixture.close().await;
}

#[cfg(unix)]
#[test]
fn a_verified_symlink_root_alias_accepts_absolute_paths_without_escaping() {
    use crate::remote::worktree_file_read::{read_in_root_with_options, WorktreeFileReadError};
    let dir = tempfile::tempdir().unwrap();
    let real_root = dir.path().join("real-root");
    std::fs::create_dir_all(real_root.join("src")).unwrap();
    std::fs::write(real_root.join("src/a.rs"), "fn ok() {}\n").unwrap();
    let alias_root = dir.path().join("alias-root");
    std::os::unix::fs::symlink(&real_root, &alias_root).unwrap();
    let canonical_root = std::fs::canonicalize(real_root).unwrap();

    let via_alias = alias_root.join("src/a.rs");
    let read = read_in_root_with_options(
        &canonical_root,
        &[alias_root.clone()],
        None,
        via_alias.to_str().unwrap(),
        Some(1),
    )
    .expect("verified alias must be accepted");
    assert_eq!(read.rel_path, "src/a.rs");
    assert_eq!(read.line, Some(1));

    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "nope\n").unwrap();
    assert_eq!(
        read_in_root_with_options(
            &canonical_root,
            &[alias_root],
            None,
            outside.to_str().unwrap(),
            None,
        )
        .unwrap_err(),
        WorktreeFileReadError::OutsideWorktree
    );
}

#[tokio::test]
async fn headless_machine_catalog_worktree_reads_work_for_machine_devices_and_hide_from_mirror() {
    let fixture = fixture_with_machine_services().await;
    let workspaces = Arc::clone(&fixture.state.machine_services.as_ref().unwrap().workspaces);
    let repo = fixture.tree.dir.path().join("headless-repo");
    ferryx_foundation::blocking::run_blocking({
        let repo = repo.clone();
        move || {
            std::fs::create_dir(&repo).unwrap();
            run_git(&repo, &["init", "-q", "-b", "main"]).unwrap();
            run_git(&repo, &["config", "user.name", "Fixture"]).unwrap();
            run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
            run_git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
            run_git(&repo, &["config", "core.autocrlf", "false"]).unwrap();
            std::fs::write(repo.join("hello.rs"), "fn main() {}\n").unwrap();
            run_git(&repo, &["add", "hello.rs"]).unwrap();
            run_git(&repo, &["commit", "-q", "-m", "init"]).unwrap();
            Ok(())
        }
    })
    .await
    .unwrap();
    let repo_str = host_path(&repo);
    let ws_id = ferryx_foundation::blocking::run_blocking({
        let workspaces = Arc::clone(&workspaces);
        move || Ok(workspaces.register_machine(&repo_str).unwrap())
    })
    .await
    .unwrap();
    ferryx_foundation::blocking::run_blocking({
        let workspaces = Arc::clone(&workspaces);
        let ws_id = ws_id.clone();
        move || {
            let manager = workspaces.worktree_manager(&ws_id, false).unwrap();
            let wt = manager.worktree_path_for(&ws_id, "lane").unwrap();
            manager
                .create_worktree(CreateWorktreeOptions::new(&ws_id, "lane", &wt))
                .unwrap();
            Ok(())
        }
    })
    .await
    .unwrap();

    // Mirror Control cannot read a non-mirror-exposed machine catalog worktree.
    let control_mirror = fixture.control_phone();
    let (status, _, body) = fixture
        .post(
            ROUTE,
            &control_mirror,
            json!({ "worktreeId": format!("{ws_id}/lane"), "path": "hello.rs" }),
        )
        .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "WORKTREE_NOT_FOUND");

    // Machine-scoped device reads the headless catalog worktree cleanly.
    let pin = fixture
        .state
        .auth_manager
        .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
        .unwrap();
    let (machine, _) = fixture
        .state
        .auth_manager
        .exchange_pairing_code(&pin, "desk")
        .unwrap();
    let (status, _, body) = fixture
        .post(
            ROUTE,
            &machine,
            json!({ "worktreeId": format!("{ws_id}/lane"), "path": "hello.rs" }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["relPath"], "hello.rs");
    assert_eq!(body["text"], "fn main() {}\n");
    fixture.close().await;
}

#[test]
fn empty_file_and_special_filenames_report_accurate_line_and_language() {
    use crate::remote::worktree_file_read::read_in_root;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("empty.txt"), "").unwrap();
    std::fs::write(dir.path().join("Dockerfile.dev"), "FROM alpine\n").unwrap();
    std::fs::write(dir.path().join(".zshrc"), "export PATH=$PATH\n").unwrap();
    std::fs::write(dir.path().join("Makefile"), "all:\n\t@true\n").unwrap();

    let empty = read_in_root(dir.path(), "empty.txt", Some(5)).unwrap();
    assert_eq!(empty.text, "");
    assert_eq!(empty.line, None);
    assert_eq!(
        read_in_root(dir.path(), "Dockerfile.dev", None)
            .unwrap()
            .language
            .as_deref(),
        Some("dockerfile")
    );
    assert_eq!(
        read_in_root(dir.path(), ".zshrc", None)
            .unwrap()
            .language
            .as_deref(),
        Some("bash")
    );
    assert_eq!(
        read_in_root(dir.path(), "Makefile", None)
            .unwrap()
            .language
            .as_deref(),
        Some("makefile")
    );
}

#[test]
fn worktree_id_root_supports_nested_slugs_and_preserves_ssh_prefix() {
    use crate::remote::worktree_file_read::{ReadRoot, WorktreeFileReadRequest};
    let nested = WorktreeFileReadRequest {
        include_binary: false,
        offset: None,
        max_bytes: None,
        version: None,
        registry_id: None,
        asset_refs: Vec::new(),
        session_id: None,
        worktree_id: Some("ws1/feat/login".into()),
        path: "src/a.rs".into(),
        line: None,
    };
    assert_eq!(
        nested.root().unwrap(),
        ReadRoot::Worktree {
            workspace_id: "ws1".into(),
            slug: "feat/login".into(),
        }
    );

    let ssh = WorktreeFileReadRequest {
        include_binary: false,
        offset: None,
        max_bytes: None,
        version: None,
        registry_id: None,
        asset_refs: Vec::new(),
        session_id: None,
        worktree_id: Some("ssh:build-box/feat/nested".into()),
        path: "src/a.rs".into(),
        line: None,
    };
    assert_eq!(
        ssh.root().unwrap(),
        ReadRoot::Worktree {
            workspace_id: "ssh:build-box".into(),
            slug: "feat/nested".into(),
        }
    );
}

#[test]
fn without_verbatim_prefix_handles_utf8_boundaries_and_nested_verbatim_prefixes() {
    use crate::remote::worktree_file_read::without_verbatim_prefix;
    // Byte index 8 lands inside `'글'` (bytes 7..10); must never panic.
    assert_eq!(
        without_verbatim_prefix(Path::new("src/한글.rs")),
        PathBuf::from("src/한글.rs")
    );
    // Non-drive / non-UNC verbatim paths with multi-byte UTF-8 must not panic and must stay
    // verbatim rather than turning into relative paths.
    assert_eq!(
        without_verbatim_prefix(Path::new(r"\\?\한글")),
        PathBuf::from(r"\\?\한글")
    );
    assert_eq!(
        without_verbatim_prefix(Path::new(r"\\?\C:\한글\a.rs")),
        PathBuf::from(r"C:\한글\a.rs")
    );
    assert_eq!(
        without_verbatim_prefix(Path::new(r"\\?\UNC\한글\share\a.rs")),
        PathBuf::from(r"\\한글\share\a.rs")
    );
    assert_eq!(
        without_verbatim_prefix(Path::new(r"\\?\unc\host\share")),
        PathBuf::from(r"\\host\share")
    );
    assert_eq!(
        without_verbatim_prefix(Path::new(r"\\?\\\?\C:\Users\me\repo\..\..\outside")),
        PathBuf::from(r"C:\Users\me\repo\..\..\outside")
    );
    // Malformed UNC tails must never synthesize a new verbatim (`\\?\`) or device (`\\.\`) prefix,
    // and calling `without_verbatim_prefix` twice must be idempotent.
    for malformed in [r"\\?\UNC\?\C:\Users\me\repo\a.rs", r"\\?\UNC\.\pipe\foo"] {
        let once = without_verbatim_prefix(Path::new(malformed));
        assert_eq!(once, PathBuf::from(malformed));
        assert_eq!(without_verbatim_prefix(&once), once);
    }
}

#[cfg(unix)]
#[test]
fn directory_symlink_outside_worktree_is_never_an_existence_oracle() {
    use crate::remote::worktree_file_read::{read_in_root, WorktreeFileReadError};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(outside.join("sub")).unwrap();
    std::fs::write(root.join("src/ok.rs"), "fn ok() {}\n").unwrap();
    std::fs::write(outside.join("secret.txt"), "secret\n").unwrap();

    std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
    std::os::unix::fs::symlink(outside.join("sub"), root.join("escape_sub")).unwrap();
    std::os::unix::fs::symlink(outside.join("missing.txt"), root.join("dangling_out")).unwrap();
    std::os::unix::fs::symlink(outside.join("missing_dir"), root.join("dangling_dir")).unwrap();
    // Multi-hop chains, `<escaping_link>/..`, and symlink loops must all answer OutsideWorktree.
    std::os::unix::fs::symlink("dangling_out", root.join("two_hop_missing")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("out_file")).unwrap();
    std::os::unix::fs::symlink("out_file", root.join("two_hop_existing")).unwrap();
    std::os::unix::fs::symlink("dangling_dir/probe.txt", root.join("hop_dangling_dir")).unwrap();
    std::os::unix::fs::symlink("escape_sub/../secret.txt", root.join("tricky_existing")).unwrap();
    std::os::unix::fs::symlink("escape_sub/../missing.txt", root.join("tricky_missing")).unwrap();
    std::os::unix::fs::symlink("loop_b", root.join("loop_a")).unwrap();
    std::os::unix::fs::symlink("loop_a", root.join("loop_b")).unwrap();
    std::os::unix::fs::symlink(root.join("src"), root.join("inside_link")).unwrap();
    std::os::unix::fs::symlink("src/missing.rs", root.join("dangling_in")).unwrap();

    // Existing, missing, multi-hop, `<escaping_link>/..`, and dangling targets leaving the root
    // all answer OutsideWorktree identically (never leaking NotFound for external paths).
    for probe in [
        "escape/secret.txt",
        "escape/does-not-exist.txt",
        "escape/deep/missing.txt",
        "dangling_out",
        "two_hop_missing",
        "two_hop_existing",
        "hop_dangling_dir",
        "tricky_existing",
        "tricky_missing",
        "loop_a",
    ] {
        assert_eq!(
            read_in_root(&root, probe, None).unwrap_err(),
            WorktreeFileReadError::OutsideWorktree,
            "probe {probe} leaked outside state"
        );
    }

    // Internal dangling symlink and ENOTDIR through a regular file answer NotFound.
    assert_eq!(
        read_in_root(&root, "dangling_in", None).unwrap_err(),
        WorktreeFileReadError::NotFound
    );
    assert_eq!(
        read_in_root(&root, "src/ok.rs/child", None).unwrap_err(),
        WorktreeFileReadError::NotFound
    );

    // An internal directory symlink stays readable and reports its canonical root-relative path.
    let ok = read_in_root(&root, "inside_link/ok.rs", Some(1)).unwrap();
    assert_eq!(ok.rel_path, "src/ok.rs");
}

#[cfg(unix)]
#[tokio::test]
async fn live_cwd_fallback_does_not_downgrade_escaping_symlink_refusal_to_not_found() {
    let fixture = fixture().await;
    let nested = fixture.tree.root.join("ui").join("src");
    std::fs::create_dir_all(&nested).unwrap();
    std::os::unix::fs::symlink(
        fixture.tree.outside.join("secret.txt"),
        fixture.tree.root.join("passwd"),
    )
    .unwrap();
    *fixture.live_cwd.lock() = Some(nested);

    // Even when live_cwd is a deeper subdirectory inside root, an escaping symlink without `..`
    // must keep its 403 FILE_OUTSIDE_WORKTREE refusal instead of retrying into 404 FILE_NOT_FOUND.
    fixture
        .refused(
            json!({ "sessionId": "local", "path": "passwd" }),
            403,
            "FILE_OUTSIDE_WORKTREE",
        )
        .await;
    fixture.close().await;
}

#[cfg(unix)]
#[test]
fn verified_root_aliases_rejects_unnormalized_symlink_parent_alias() {
    use crate::remote::worktree_file_read::{read_in_root_with_options, WorktreeFileReadError};
    let dir = tempfile::tempdir().unwrap();
    let real_root = dir.path().join("real");
    let real_sub = real_root.join("sub");
    let decoy = dir.path().join("decoy");
    std::fs::create_dir_all(&real_sub).unwrap();
    std::fs::create_dir_all(&decoy).unwrap();
    std::fs::write(decoy.join("other.txt"), "nope\n").unwrap();
    std::os::unix::fs::symlink(real_sub, decoy.join("link")).unwrap();

    // `decoy/link/..` canonicalizes to `real`, but its lexical spelling is `decoy`, which does
    // NOT canonicalize to `real` and must never be admitted as an allowed root alias.
    let tricky_alias = decoy.join("link").join("..");
    let probe = decoy.join("other.txt");
    assert_eq!(
        read_in_root_with_options(
            &real_root,
            &[tricky_alias],
            None,
            probe.to_str().unwrap(),
            None,
        )
        .unwrap_err(),
        WorktreeFileReadError::OutsideWorktree
    );
}

#[test]
fn relative_root_never_admits_external_absolute_paths() {
    use crate::remote::worktree_file_read::{read_in_root, WorktreeFileReadError};
    let external = std::env::temp_dir().join("ferryx-nonexistent-external-probe.txt");
    assert_eq!(
        read_in_root(Path::new("."), external.to_str().unwrap(), None).unwrap_err(),
        WorktreeFileReadError::OutsideWorktree
    );
}

#[test]
fn without_verbatim_prefix_preserves_volume_guid_and_non_drive_namespaces() {
    use crate::remote::worktree_file_read::without_verbatim_prefix;
    assert_eq!(
        without_verbatim_prefix(Path::new(r"\\?\C:\Users\me\repo\a.rs")),
        PathBuf::from(r"C:\Users\me\repo\a.rs")
    );
    assert_eq!(
        without_verbatim_prefix(Path::new(r"\\?\UNC\files\share\repo\a.rs")),
        PathBuf::from(r"\\files\share\repo\a.rs")
    );
    // Must never turn Volume GUID, GLOBALROOT, or arbitrary verbatim strings into relative paths.
    for kept in [
        r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\outside\secret.txt",
        r"\\?\GLOBALROOT\Device\HarddiskVolume1\Windows\win.ini",
        r"\\?\src\a.rs",
    ] {
        assert_eq!(
            without_verbatim_prefix(Path::new(kept)),
            PathBuf::from(kept),
            "must keep {kept} verbatim"
        );
    }
}

#[test]
fn windows_short_root_candidate_rejects_unc_device_and_mismatched_prefixes() {
    use crate::remote::worktree_file_read::windows_short_root_candidate;
    let root = Path::new(r"C:\Users\runneradmin\ferryx");
    // Same drive and at least as deep: returns ONLY the single ancestor at root depth.
    assert_eq!(
        windows_short_root_candidate(Path::new(r"C:\Users\RUNNER~1\ferryx\src\a.rs"), root),
        Some(PathBuf::from(r"C:\Users\RUNNER~1\ferryx"))
    );
    // UNC, Win32 device, mismatched drive, root-relative, and shorter paths are rejected before
    // any filesystem canonicalize syscall.
    for rejected in [
        r"\\attacker.example\share\x",
        r"//attacker.example/share/x",
        r"\\.\pipe\ferryx",
        r"\\?\Volume{1234}\repo\a.rs",
        r"D:\Users\RUNNER~1\ferryx\src\a.rs",
        r"\Windows\System32\drivers\etc\hosts",
        r"C:\Users\RUNNER~1",
    ] {
        assert_eq!(
            windows_short_root_candidate(Path::new(rejected), root),
            None,
            "must reject {rejected}"
        );
    }
    // Same UNC host+share root still yields only the single root-depth ancestor.
    let unc_root = Path::new(r"\\corp\share\team\ferryx");
    assert_eq!(
        windows_short_root_candidate(Path::new(r"\\CORP\SHARE\TEAM~1\ferryx\src\a.rs"), unc_root),
        Some(PathBuf::from(r"\\CORP\SHARE\TEAM~1\ferryx"))
    );
    assert_eq!(
        windows_short_root_candidate(
            Path::new(r"\\attacker\share\team\ferryx\src\a.rs"),
            unc_root
        ),
        None
    );
}

#[tokio::test]
async fn live_cwd_takes_precedence_over_same_named_root_file_and_falls_back_to_root() {
    let fixture = fixture().await;
    let sub = fixture.tree.root.join("ui");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(
        fixture.tree.root.join("package.json"),
        "{\"name\":\"root\"}\n",
    )
    .unwrap();
    std::fs::write(sub.join("package.json"), "{\"name\":\"ui\"}\n").unwrap();
    *fixture.live_cwd.lock() = Some(sub);

    // Same-named file in live_cwd must not be shadowed by the root file.
    let (status, body) = fixture
        .read(json!({ "sessionId": "local", "path": "package.json" }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["relPath"], "ui/package.json");
    assert_eq!(body["text"], "{\"name\":\"ui\"}\n");

    // Root-relative path that does not exist under live_cwd still falls back to root.
    let (status, body) = fixture
        .read(json!({ "sessionId": "local", "path": "src/a.rs" }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["relPath"], "src/a.rs");
    fixture.close().await;
}

/// Prints `text` in one session's terminal.
fn show(fixture: &Fixture, session_id: &str, text: &str) {
    let _ = fixture.hub.register_session(session_id);
    fixture
        .hub
        .publish(session_id, format!("{text}\r\n").into_bytes());
}

async fn control_read(fixture: &Fixture, body: Value) -> (u16, Value) {
    let token = fixture.control_phone();
    let (status, _, body) = fixture.post(ROUTE, &token, body).await;
    (status, body)
}

fn assert_refused(result: (u16, Value), status: u16, code: &str) {
    assert_eq!(result.0, status, "{}", result.1);
    assert_eq!(result.1["error"]["code"], code, "{}", result.1);
}

#[tokio::test]
async fn a_control_device_reads_outside_the_worktree_only_what_its_own_session_showed() {
    let fixture = fixture().await;
    let secret = fixture.tree.outside.join("secret.txt");
    let path = secret.to_str().unwrap();
    let body = json!({ "sessionId": "local", "path": path });

    let refused = control_read(&fixture, body.clone()).await;
    assert_refused(refused, 403, "FILE_NOT_SHOWN_IN_SESSION");

    show(&fixture, "shared", path);
    show(&fixture, "local", &format!("{path}.bak"));
    let refused = control_read(&fixture, body.clone()).await;
    assert_refused(refused, 403, "FILE_NOT_SHOWN_IN_SESSION");

    show(
        &fixture,
        "local",
        &format!("wrote \u{1b}[32m{path}\u{1b}[0m"),
    );
    let (status, file) = control_read(&fixture, body.clone()).await;
    assert_eq!(status, 200, "{file}");
    assert_eq!(file["text"], "secret\n");

    let (status, file) = fixture.read(body).await;
    assert_ne!(
        status, 200,
        "a View device stays inside the worktree: {file}"
    );
    fixture.close().await;
}

#[tokio::test]
async fn a_path_named_only_in_the_session_transcript_opens() {
    let fixture = fixture().await;
    let secret = fixture.tree.outside.join("secret.txt");
    let home = fixture.tree.dir.path().join("home");
    let sessions = home.join(".omo/agent/sessions/proj");
    std::fs::create_dir_all(&sessions).unwrap();
    let message = json!({
        "type": "message",
        "id": "a1",
        "message": { "role": "assistant", "content": [
            { "type": "text", "text": format!("See [the note](file://{}).", secret.display()) }
        ] }
    });
    std::fs::write(
        sessions.join("2026-09-25T00-00-00-000Z_local.jsonl"),
        format!("{{\"type\":\"session\",\"id\":\"local\",\"cwd\":\"/proj\"}}\n{message}\n"),
    )
    .unwrap();
    *fixture.state.agent_history_home.write() = Some(home);

    let (status, file) = control_read(
        &fixture,
        json!({ "sessionId": "local", "path": secret.to_str().unwrap() }),
    )
    .await;
    assert_eq!(status, 200, "{file}");
    fixture.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn shown_symlinks_and_sensitive_files_stay_closed() {
    let fixture = fixture().await;
    let outside = &fixture.tree.outside;
    let link = outside.join("link.txt");
    std::os::unix::fs::symlink(outside.join("secret.txt"), &link).unwrap();
    std::fs::create_dir(outside.join(".ssh")).unwrap();
    let key = outside.join(".ssh/id_ed25519");
    std::fs::write(&key, "key\n").unwrap();
    for (path, code) in [(link, "FILE_OUTSIDE_WORKTREE"), (key, "PERMISSION_DENIED")] {
        let path = path.to_str().unwrap().to_string();
        show(&fixture, "local", &path);
        let refused = control_read(&fixture, json!({ "sessionId": "local", "path": path })).await;
        assert_refused(refused, 403, code);
    }
    fixture.close().await;
}

#[tokio::test]
async fn binary_chunks_carry_one_version_and_refuse_a_changed_file() {
    let fixture = fixture().await;
    let body =
        json!({ "sessionId": "local", "path": "logo.png", "includeBinary": true, "maxBytes": 8 });
    let (status, first) = fixture.read(body.clone()).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(
        (first["bytesRead"].as_u64(), first["eof"].as_bool()),
        (Some(8), Some(false))
    );
    let version = first["version"].as_str().unwrap().to_string();

    let mut next = body.clone();
    next["offset"] = json!(8);
    fixture.refused(next.clone(), 400, "INVALID_REQUEST").await;
    next["version"] = json!(version);
    let (status, second) = fixture.read(next.clone()).await;
    assert_eq!(status, 200, "{second}");
    let mut past = next.clone();
    past["offset"] = json!(1_000_000);
    fixture.refused(past, 400, "INVALID_REQUEST").await;

    std::fs::write(
        fixture.tree.root.join("logo.png"),
        b"\x89PNG changed and longer than before",
    )
    .unwrap();
    fixture.refused(next, 409, "FILE_CHANGED").await;
    fixture.close().await;
}

#[tokio::test]
async fn document_assets_outside_the_worktree_must_be_referenced_and_harmless() {
    let fixture = fixture().await;
    let outside = &fixture.tree.outside;
    let document = outside.join("note.md");
    std::fs::write(&document, "![a](shot.png) ![k](.ssh/key.png)").unwrap();
    std::fs::write(outside.join("shot.png"), b"png").unwrap();
    std::fs::write(outside.join("sibling.png"), b"png").unwrap();
    std::fs::create_dir(outside.join(".ssh")).unwrap();
    std::fs::write(outside.join(".ssh/key.png"), b"png").unwrap();
    let path = document.to_str().unwrap();
    show(&fixture, "local", path);
    let asset = |reference: &str| json!({ "sessionId": "local", "path": path, "includeBinary": true, "assetRefs": [reference] });

    let (status, file) = control_read(&fixture, asset("shot.png")).await;
    assert_eq!(status, 200, "{file}");
    assert_eq!(file["mediaType"], "image/png");
    let refused = control_read(&fixture, asset("sibling.png")).await;
    assert_refused(refused, 403, "FILE_ASSET_REFUSED");
    let refused = control_read(&fixture, asset(".ssh/key.png")).await;
    assert_refused(refused, 403, "PERMISSION_DENIED");
    let (status, file) = fixture.read(asset("shot.png")).await;
    assert_ne!(
        status, 200,
        "a View device stays inside the worktree: {file}"
    );
    fixture.close().await;
}
