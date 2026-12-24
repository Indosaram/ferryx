use super::*;
use crate::remote::backend::{RemoteSessionBackend, RemoteSessionDetails};
use crate::terminal::{SessionAttachment, TerminalSignal};
use futures_util::future::BoxFuture;

struct LiveCwdBackend {
    worktree: PathBuf,
    live: Option<PathBuf>,
}

impl RemoteSessionBackend for LiveCwdBackend {
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async { vec!["s1".to_string()] })
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        let worktree = self.worktree.clone();
        Box::pin(async move {
            if session_id != "s1" {
                return Err("unknown session".into());
            }
            Ok(RemoteSessionDetails {
                session_id: session_id.into(),
                workspace_id: None,
                worktree_label: None,
                worktree_path: Some(worktree),
                running: true,
                cols: 80,
                rows: 24,
                hub_owned: false,
            })
        })
    }
    fn live_cwd<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Option<PathBuf>> {
        let live = (session_id == "s1").then(|| self.live.clone()).flatten();
        Box::pin(async move { live })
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
    fn resize<'a>(
        &'a self,
        _id: &'a str,
        _c: u16,
        _r: u16,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn signal<'a>(
        &'a self,
        _id: &'a str,
        _s: TerminalSignal,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

/// Same session, projected into an SSH workspace the way the daemon's metadata does.
struct SshWorkspace(LiveCwdBackend);

impl RemoteSessionBackend for SshWorkspace {
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        self.0.list_sessions()
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        Box::pin(async move {
            let mut details = self.0.describe_session(session_id).await?;
            details.workspace_id = Some("ssh:build-box".into());
            Ok(details)
        })
    }
    fn attach_with_sequence<'a>(
        &'a self,
        session_id: &'a str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
        self.0.attach_with_sequence(session_id, after_sequence)
    }
    fn write_input<'a>(
        &'a self,
        id: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        self.0.write_input(id, data)
    }
    fn resize<'a>(&'a self, id: &'a str, c: u16, r: u16) -> BoxFuture<'a, Result<(), String>> {
        self.0.resize(id, c, r)
    }
    fn signal<'a>(
        &'a self,
        id: &'a str,
        s: TerminalSignal,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.0.signal(id, s)
    }
}

/// Same session, projected into an arbitrary workspace id.
struct SshWorkspaceNamed(LiveCwdBackend, &'static str);

impl RemoteSessionBackend for SshWorkspaceNamed {
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        self.0.list_sessions()
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        Box::pin(async move {
            let mut details = self.0.describe_session(session_id).await?;
            details.workspace_id = Some(self.1.into());
            Ok(details)
        })
    }
    fn attach_with_sequence<'a>(
        &'a self,
        session_id: &'a str,
        after_sequence: Option<u64>,
    ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
        self.0.attach_with_sequence(session_id, after_sequence)
    }
    fn write_input<'a>(
        &'a self,
        id: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        self.0.write_input(id, data)
    }
    fn resize<'a>(&'a self, id: &'a str, c: u16, r: u16) -> BoxFuture<'a, Result<(), String>> {
        self.0.resize(id, c, r)
    }
    fn signal<'a>(
        &'a self,
        id: &'a str,
        s: TerminalSignal,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.0.signal(id, s)
    }
}

fn req(path: &str, cwd: Option<&str>) -> super::super::machine_protocol::FileReadRequest {
    super::super::machine_protocol::FileReadRequest {
        request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
        session_id: Some("s1".into()),
        cwd: cwd.map(str::to_owned),
        path: path.into(),
        offset: 0,
        length: 16,
        copy: false,
    }
}

#[tokio::test]
async fn relative_path_anchors_on_live_shell_cwd_before_worktree() {
    // The live cwd must be absolute on the host OS; "/wt" has no drive on Windows.
    let worktree = std::env::temp_dir().join("wt");
    let live = worktree.join("sub").join("dir");
    let backend = LiveCwdBackend {
        worktree,
        live: Some(live.clone()),
    };
    let base = file_read_session_base(&backend, &req("shot.png", None))
        .await
        .ok()
        .flatten();
    assert_eq!(base, Some(live), "live cwd must win over worktree_path");
}

#[tokio::test]
async fn relative_path_refuses_worktree_and_stale_supplied_cwd_without_live_cwd() {
    let backend = LiveCwdBackend {
        worktree: PathBuf::from("/wt"),
        live: None,
    };
    for cwd in [None, Some("/other")] {
        let refusal = match file_read_session_base(&backend, &req("shot.png", cwd)).await {
            Err(refusal) => refusal,
            Ok(_) => panic!("unknown live cwd must not use a fallback"),
        };
        let response = refusal.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "REMOTE_CWD_UNKNOWN");
    }
    let absolute = std::env::temp_dir().join("file-preview.txt");
    for path in [absolute.to_str().unwrap(), "~/file-preview.txt"] {
        assert!(matches!(
            file_read_session_base(&backend, &req(path, None)).await,
            Ok(None)
        ));
    }
}

#[tokio::test]
async fn an_ssh_session_on_this_host_is_refused_before_any_path_resolution() {
    // The shell runs on the SSH remote: no path it printed names a file on this host.
    let backend = LiveCwdBackend {
        worktree: PathBuf::from("/remote/proj"),
        live: None,
    };
    let backend = SshWorkspace(backend);
    for (path, cwd) in [
        ("shot.png", None),
        ("/etc/hosts", None),
        ("~/.bashrc", None),
        ("a.txt", Some("/remote/proj")),
    ] {
        let refused = ensure_file_read_session_is_host_local(&backend, &req(path, cwd)).await;
        assert!(
            refused.is_err(),
            "{path} must be refused for an SSH session"
        );
    }
    // A session-less request (absolute path or explicit cwd) is unaffected.
    let mut sessionless = req("/etc/hosts", None);
    sessionless.session_id = None;
    assert!(
        ensure_file_read_session_is_host_local(&backend, &sessionless)
            .await
            .is_ok()
    );
    // A host-local PTY session is unaffected.
    let local = LiveCwdBackend {
        worktree: PathBuf::from("/wt"),
        live: None,
    };
    assert!(
        ensure_file_read_session_is_host_local(&local, &req("shot.png", None))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn an_unresolvable_or_relayed_session_is_refused_not_served_from_this_host() {
    let backend = LiveCwdBackend {
        worktree: PathBuf::from("/wt"),
        live: None,
    };
    // The lookup fails (e.g. the SSH project no longer resolves): fail closed.
    let mut unknown = req("/etc/hosts", None);
    unknown.session_id = Some("gone".into());
    assert!(ensure_file_read_session_is_host_local(&backend, &unknown)
        .await
        .is_err());
    // A session relayed from another paired host runs its shell on a third machine.
    let mut relayed = req("shot.png", Some("/wt"));
    relayed.session_id = Some("daemon-session:abc".into());
    assert!(ensure_file_read_session_is_host_local(&backend, &relayed)
        .await
        .is_err());
    let paired = SshWorkspaceNamed(
        LiveCwdBackend {
            worktree: PathBuf::from("/wt"),
            live: None,
        },
        "daemon:host-b",
    );
    assert!(
        ensure_file_read_session_is_host_local(&paired, &req("shot.png", None))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn live_shell_cwd_wins_over_the_desktop_supplied_cwd() {
    // The desktop always sends the session's stored spawn cwd; the shell may have cd'ed since.
    // Both paths must be absolute on the host OS; "/wt" has no drive on Windows.
    let worktree = std::env::temp_dir().join("wt");
    let live = worktree.join("sub").join("dir");
    let worktree_text = worktree.to_str().expect("UTF-8 temp dir").to_owned();
    let backend = LiveCwdBackend {
        worktree: worktree.clone(),
        live: Some(live.clone()),
    };
    let mut request = req("shot.png", Some(&worktree_text));
    let base = file_read_session_base(&backend, &request)
        .await
        .ok()
        .flatten();
    assert_eq!(base, Some(live.clone()));
    apply_file_read_session_base(&mut request, base.as_deref());
    let resolved = crate::paired_host::file_read::resolve_host_path(
        &request.path,
        request.cwd.as_deref(),
        None,
        base.as_deref(),
    )
    .unwrap();
    assert_eq!(resolved, live.join("shot.png"));
    // Absolute and home paths never consult the session.
    let absolute = worktree.join("abs").join("x.png");
    let absolute = absolute.to_str().expect("UTF-8 temp dir");
    assert_eq!(
        file_read_session_base(&backend, &req(absolute, Some(&worktree_text)))
            .await
            .ok()
            .flatten(),
        None
    );
}
