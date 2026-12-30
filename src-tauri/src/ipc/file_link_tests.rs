//! Desktop integration tests for terminal file links (`DaemonServer`,
//! `cmd_terminal_spawn`, and `ipc::browser` admission).
//!
//! Pure unit tests for `file_link` live in `crates/ferryx-file-preview/src/file_link_tests.rs`.

use super::*;
use crate::ipc::error::{IpcError, IpcErrorCode};
use std::path::PathBuf;

#[tokio::test]
async fn command_rejects_missing_paths_remote_specs_and_unknown_editors() {
    use crate::ipc::browser::open_file_path_request;

    let missing = open_file_path_request(
        None,
        "/nonexistent/ferryx/file-link/does-not-exist.rs".into(),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect_err("missing file must be an error");
    assert_eq!(missing.code, IpcErrorCode::InvalidPath);

    let remote = open_file_path_request(
        None,
        "deploy@build-host:/srv/app/main.rs".into(),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect_err("remote spec must be an error");
    assert_eq!(remote.code, IpcErrorCode::Unsupported);

    let editor = open_file_path_request(
        None,
        "/nonexistent/ferryx/file-link/does-not-exist.rs".into(),
        None,
        None,
        None,
        None,
        Some("emacs".into()),
    )
    .await
    .expect_err("unknown editor must be an error");
    assert_eq!(editor.code, IpcErrorCode::InvalidArgument);

    let column = open_file_path_request(
        None,
        "/nonexistent/ferryx/file-link/does-not-exist.rs".into(),
        None,
        None,
        None,
        Some(3),
        None,
    )
    .await
    .expect_err("column without line must be an error");
    assert_eq!(column.code, IpcErrorCode::InvalidArgument);
}

/// Resolves a file link against the *live* cwd of a real local terminal
/// session through the existing daemon session machinery. The requested file
/// deliberately does not exist, so no desktop application is ever launched;
/// the structured error carries the resolved absolute path as proof.
#[cfg(unix)]
#[tokio::test]
async fn session_id_resolves_the_live_local_terminal_cwd() {
    use crate::daemon::client::DaemonClient;
    use crate::daemon::server::DaemonServer;
    use crate::ipc::browser::open_file_path_request;
    use crate::ipc::{cmd_terminal_close, cmd_terminal_spawn, SpawnTerminalRequest};
    use crate::worktree::{run_git, WorkspaceRegistry};
    use std::sync::Arc;
    use tauri::Manager;

    let repo = tempfile::tempdir().expect("repo tempdir");
    run_git(repo.path(), &["init"]).expect("git init");
    run_git(repo.path(), &["config", "user.email", "test@example.com"]).expect("git email");
    run_git(repo.path(), &["config", "user.name", "Test User"]).expect("git name");
    std::fs::write(repo.path().join("README.md"), "initial\n").expect("README");
    run_git(repo.path(), &["add", "README.md"]).expect("git add");
    run_git(repo.path(), &["commit", "-m", "initial"]).expect("git commit");

    let registry = WorkspaceRegistry::new();
    registry
        .register("workspace-file-link", repo.path())
        .expect("register workspace");

    let socket_dir = tempfile::tempdir().expect("socket tempdir");
    let socket_path = socket_dir.path().join("file_link_daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind uds");
    let server = Arc::new(DaemonServer::new());
    let accept_server = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let server = Arc::clone(&accept_server);
            tokio::spawn(async move { server.handle_client(stream).await });
        }
    });

    let daemon_client = Arc::new(DaemonClient::new_with_socket(socket_path));
    daemon_client
        .register_workspace("workspace-file-link", &repo.path().to_string_lossy())
        .await
        .expect("register workspace on daemon");

    let app = tauri::test::mock_builder()
        .manage(Arc::clone(&daemon_client))
        .manage(registry.clone())
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("mock app");

    let client_state = app.state::<Arc<DaemonClient>>();
    let registry_state = app.state::<WorkspaceRegistry>();
    let spawned = cmd_terminal_spawn(
        app.handle().clone(),
        client_state.clone(),
        registry_state,
        SpawnTerminalRequest {
            workspace_id: "workspace-file-link".into(),
            worktree: None,
            cwd: None,
            cols: Some(80),
            rows: Some(24),
            client_request_id: None,
            shell: Some("/bin/sh".into()),
            startup: None,
            inherit_from_session_id: None,
            // Ordinary spawn fixture does not prepare a local split.
            create_only: None,
            prepared_local_split: None,
            remaining_ms: None,
            session_id: None,
        },
    )
    .await
    .expect("spawn terminal");

    let nested = repo.path().join("changed-directory");
    std::fs::create_dir(&nested).expect("nested directory");
    let mut attachment = daemon_client
        .attach(&spawned.session_id, None)
        .await
        .expect("subscribe before cd");
    daemon_client.write_terminal(&spawned.session_id,
        b"cd changed-directory && printf '\\106\\111\\114\\105\\137\\103\\127\\104\\137\\122\\105\\101\\104\\131\\n'\n".to_vec())
        .await.expect("change directory");
    let mut messages = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let mut output = Vec::new();
        while let Some(message) = attachment.messages.recv().await {
            messages.push(format!("{message:?}"));
            match message {
                crate::daemon::DaemonStreamMessage::Output { data, .. } => {
                    output.extend_from_slice(&data);
                }
                // A pump that fell behind resends history: the missing part or all of it.
                crate::daemon::DaemonStreamMessage::Lagged {
                    history,
                    replay_is_delta,
                    ..
                } => {
                    if replay_is_delta != Some(true) {
                        output.clear();
                    }
                    output.extend_from_slice(&history);
                }
                _ => {}
            }
            if output
                .windows(b"FILE_CWD_READY".len())
                .any(|w| w == b"FILE_CWD_READY")
            {
                return;
            }
        }
        panic!("output stream closed before cd completed");
    })
    .await
    .unwrap_or_else(|_| panic!("cd did not complete; received {messages:#?}"));

    let error = open_file_path_request(
        Some(&daemon_client),
        "no-such-file-from-live-cwd.rs".into(),
        None,
        Some(spawned.session_id.clone()),
        None,
        None,
        None,
    )
    .await
    .expect_err("missing file must error with the session-resolved path");
    assert_eq!(error.code, IpcErrorCode::InvalidPath);
    let resolved = error
        .details
        .as_ref()
        .and_then(|d| d["path"].as_str())
        .expect("resolved path detail")
        .to_string();
    let expected = std::fs::canonicalize(&nested)
        .expect("canonical repo")
        .join("no-such-file-from-live-cwd.rs");
    assert_eq!(
        std::path::Path::new(&resolved)
            .parent()
            .and_then(|p| std::fs::canonicalize(p).ok()),
        expected.parent().map(PathBuf::from),
        "resolved {resolved} should sit in the live session cwd"
    );

    cmd_terminal_close(client_state.clone(), spawned.session_id.clone(), None)
        .await
        .expect("close terminal");
    attachment.stream_task.abort();
    server_task.abort();
}

// --- R3-RS-1: fetched remote cache files never launch through the OS opener ---

struct FetchedCache {
    _dir: tempfile::TempDir,
    root: PathBuf,
    cache_root: PathBuf,
    outside_dir: PathBuf,
}

fn fetched_cache() -> FetchedCache {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_root = dir.path().join("cache");
    let root = crate::ipc::remote_file::remote_files_root(&cache_root);
    let outside_dir = dir.path().join("local");
    std::fs::create_dir_all(&outside_dir).unwrap();
    FetchedCache {
        _dir: dir,
        root,
        cache_root,
        outside_dir,
    }
}

impl FetchedCache {
    fn fetch(&self, remote_path: &str) -> String {
        let local =
            crate::ipc::remote_file::remote_cache_path(&self.cache_root, "ssh:ws", remote_path);
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(&local, b"payload").unwrap();
        local.to_string_lossy().into_owned()
    }
}

async fn admit(
    cache: &FetchedCache,
    path: &str,
    session_id: Option<&str>,
    editor: EditorTarget,
) -> Result<Option<String>, IpcError> {
    crate::ipc::browser::admit_file_open(
        None,
        path,
        None,
        session_id.map(str::to_string),
        session_id.map(|_| "ssh:0123abcd".to_string()),
        editor,
        Some(cache.root.clone()),
    )
    .await
}

fn assert_not_launchable(result: Result<Option<String>, IpcError>, path: &str) {
    let error = result.expect_err("a fetched launcher must not reach the OS opener");
    assert_eq!(error.code, IpcErrorCode::Unsupported, "{path}");
    assert_eq!(
        error.details.as_ref().and_then(|d| d["reason"].as_str()),
        Some("remoteFileNotLaunchable"),
        "{path}"
    );
}

#[tokio::test]
async fn system_open_refuses_fetched_launchers_from_a_remote_workspace() {
    let cache = fetched_cache();
    for remote in [
        "/srv/run.bat",
        "/srv/run.command",
        "/srv/x.terminal",
        "/srv/setup.exe",
        "/srv/evil.py",
        "/srv/main.rs",
        "/srv/x.rb",
    ] {
        let local = cache.fetch(remote);
        assert_not_launchable(
            admit(&cache, &local, Some("ssh-session"), EditorTarget::System).await,
            remote,
        );
    }
}

#[tokio::test]
async fn system_open_allows_fetched_passive_documents() {
    let cache = fetched_cache();
    for remote in [
        "/srv/a.png",
        "/srv/doc.pdf",
        "/srv/notes.txt",
        "/srv/run.log",
        "/srv/README.md",
    ] {
        let local = cache.fetch(remote);
        admit(&cache, &local, Some("ssh-session"), EditorTarget::System)
            .await
            .unwrap_or_else(|error| panic!("{remote} must stay openable: {error:?}"));
    }
}

#[tokio::test]
async fn editor_cli_targets_may_open_fetched_launchers() {
    let cache = fetched_cache();
    let local = cache.fetch("/srv/run.bat");
    for editor in [
        EditorTarget::VsCode,
        EditorTarget::Cursor,
        EditorTarget::Zed,
    ] {
        admit(&cache, &local, Some("ssh-session"), editor)
            .await
            .unwrap_or_else(|error| panic!("{editor:?} must open the file as text: {error:?}"));
    }
}

#[tokio::test]
async fn sessionless_system_open_refuses_fetched_launchers_but_not_local_files() {
    let cache = fetched_cache();
    let launcher = cache.fetch("/srv/run.command");
    assert_not_launchable(
        admit(&cache, &launcher, None, EditorTarget::System).await,
        &launcher,
    );

    let image = cache.fetch("/srv/a.png");
    admit(&cache, &image, None, EditorTarget::System)
        .await
        .expect("a fetched image opens with the default app");

    let local_script = cache.outside_dir.join("build.command");
    std::fs::write(&local_script, b"echo local").unwrap();
    admit(
        &cache,
        &local_script.to_string_lossy(),
        None,
        EditorTarget::System,
    )
    .await
    .expect("a local file outside the remote cache is not this guard's business");
}
