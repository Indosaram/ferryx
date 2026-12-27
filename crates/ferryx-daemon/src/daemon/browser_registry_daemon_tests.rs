use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use ferryx_browser::browser::sync::shared_merge::ProjectedBrowserView;
use ferryx_foundation::ipc_error::IpcErrorCode;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{
    BrowserRegistryOp, BrowserRegistrySnapshot, BrowserRegistryTabSection, DaemonRequest,
    DaemonResponse, OptionalPatch, BROWSER_REGISTRY_CAPABILITY, BROWSER_REGISTRY_TAB_CLOSED_CODE,
    DAEMON_EVENT_BROWSER_REGISTRY_CHANGED, DAEMON_PROTOCOL_VERSION, HANDSHAKE_FULL_CAPABILITIES_V1,
};
use crate::daemon::server::DaemonServer;

fn decode_projected(snapshot: &BrowserRegistrySnapshot) -> ProjectedBrowserView {
    serde_json::from_value(
        snapshot
            .projected
            .clone()
            .expect("projected snapshot present"),
    )
    .expect("valid projected view")
}

#[tokio::test]
async fn daemon_two_local_clients_concurrent_apply_rebase_tab_closed_and_events() {
    let root = tempfile::Builder::new()
        .prefix("fx-breg")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let data_dir = root.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();

    let server = Arc::new(DaemonServer::new_with_paths(
        Some(data_dir.join("config.json")),
        Some(data_dir.join("auth.json")),
    ));
    let serving = Arc::clone(&server);
    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let serving = Arc::clone(&serving);
            tokio::spawn(async move { serving.handle_client(stream).await });
        }
    });

    let client_a = DaemonClient::new_with_socket(socket.clone());
    let client_b = DaemonClient::new_with_socket(socket);

    assert!(client_a
        .supports_capability(BROWSER_REGISTRY_CAPABILITY)
        .await
        .unwrap());

    // Subscribe to daemon remote events before applying ops.
    let mut remote_events = client_a.subscribe_remote_events().await.unwrap();

    // Client A opens tab-1 at rev 1.
    let a1 = client_a
        .browser_registry_apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-1".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "https://example.com/1".into(),
                title: "One".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            Some(0),
        )
        .await
        .unwrap();
    assert_eq!(a1.revision, 1);
    assert!(!a1.rebased);

    // Client B also based on rev 0 opens tab-2 -> rebased onto rev 1 -> rev 2.
    let b1 = client_b
        .browser_registry_apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-2".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "https://example.com/2".into(),
                title: "Two".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            Some(0),
        )
        .await
        .unwrap();
    assert_eq!(b1.revision, 2);
    assert!(b1.rebased);

    // Both clients observe revision 2 with both tabs.
    let snap_a = client_a.browser_registry_get(None).await.unwrap();
    let snap_b = client_b.browser_registry_get(None).await.unwrap();
    assert_eq!(snap_a.revision, 2);
    assert_eq!(snap_b.revision, 2);
    assert_eq!(decode_projected(&snap_a).tabs.len(), 2);
    assert_eq!(decode_projected(&snap_b).tabs.len(), 2);

    // Client A closes tab-1 -> rev 3; Client B tries to navigate tab-1 with stale baseRevision=2 -> TAB_CLOSED!
    let closed = client_a
        .browser_registry_apply(
            vec![BrowserRegistryOp::CloseTab {
                tab_id: "tab-1".into(),
            }],
            Some(2),
        )
        .await
        .unwrap();
    assert_eq!(closed.revision, 3);

    let err = client_b
        .browser_registry_apply(
            vec![BrowserRegistryOp::NavigateTab {
                tab_id: "tab-1".into(),
                url: "https://example.com/too-late".into(),
                title: None,
                favicon_url: OptionalPatch::Keep,
                page_state: OptionalPatch::Keep,
                engine_hint: OptionalPatch::Keep,
            }],
            Some(2),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.code,
        IpcErrorCode::Custom(BROWSER_REGISTRY_TAB_CLOSED_CODE.to_string())
    );

    // Verify browserRegistryChanged events arrived over SubscribeRemoteEvents with revisions 1, 2, 3.
    let mut seen_revs = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while seen_revs.len() < 3 {
            let ev = remote_events.recv().await.expect("event stream open");
            if ev.event == DAEMON_EVENT_BROWSER_REGISTRY_CHANGED {
                seen_revs.push(ev.payload["revision"].as_u64().unwrap());
            }
        }
    })
    .await
    .expect("browserRegistryChanged events received");
    assert_eq!(seen_revs, vec![1, 2, 3]);

    accept_task.abort();
}

#[tokio::test]
async fn older_client_and_older_daemon_without_browser_registry_v1_stay_compatible() {
    let root = tempfile::Builder::new()
        .prefix("fx-breg-old")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

    // 1. An older client that ignores browserRegistryV1 talks to the new DaemonServer cleanly.
    let new_socket = root.path().join("new.sock");
    let new_listener = tokio::net::UnixListener::bind(&new_socket).unwrap();
    let server = Arc::new(DaemonServer::new());
    let serving = Arc::clone(&server);
    let new_task = tokio::spawn(async move {
        if let Ok((stream, _)) = new_listener.accept().await {
            serving.handle_client(stream).await;
        }
    });

    let stream = tokio::net::UnixStream::connect(&new_socket).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_half
        .write_all(
            format!(
                "{{\"type\":\"handshake\",\"version\":{}}}\n",
                DAEMON_PROTOCOL_VERSION
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let hs: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(
        hs,
        DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            ref capabilities,
            ..
        } if capabilities.iter().any(|c| c == BROWSER_REGISTRY_CAPABILITY)
    ));
    write_half
        .write_all(b"{\"type\":\"ping\"}\n")
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(line.trim()).unwrap(),
        DaemonResponse::Pong
    ));
    drop(write_half);
    new_task.await.unwrap();

    // 2. New DaemonClient talking to an older daemon without browserRegistryV1 refuses locally
    //    with DaemonUpgradeRequired without ever sending an unrecognized request.
    let old_socket = root.path().join("old.sock");
    let old_listener = tokio::net::UnixListener::bind(&old_socket).unwrap();
    let saw_registry_req = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_registry_req);
    let old_task = tokio::spawn(async move {
        if let Ok((stream, _)) = old_listener.accept().await {
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut buf = String::new();
            while reader.read_line(&mut buf).await.unwrap_or(0) > 0 {
                let req: DaemonRequest = serde_json::from_str(buf.trim()).unwrap();
                buf.clear();
                let resp = match req {
                    DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                        version: DAEMON_PROTOCOL_VERSION,
                        pid: std::process::id(),
                        epoch: 1,
                        binary_path: None,
                        binary_mtime_ms: None,
                        daemon_version: None,
                        capabilities: vec![HANDSHAKE_FULL_CAPABILITIES_V1.to_string()],
                        admission_time_unix_ms: None,
                    },
                    DaemonRequest::BrowserRegistryGet { .. }
                    | DaemonRequest::BrowserRegistryApply { .. } => {
                        saw_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        DaemonResponse::Error {
                            message: "Malformed request".into(),
                            code: None,
                            details: None,
                        }
                    }
                    _ => DaemonResponse::Pong,
                };
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                let _ = write_half.write_all(out.as_bytes()).await;
            }
        }
    });

    let client = DaemonClient::new_with_socket(old_socket);
    let get_err = client.browser_registry_get(None).await.unwrap_err();
    assert_eq!(get_err.code, IpcErrorCode::DaemonUpgradeRequired);
    let apply_err = client
        .browser_registry_apply(Vec::new(), None)
        .await
        .unwrap_err();
    assert_eq!(apply_err.code, IpcErrorCode::DaemonUpgradeRequired);
    assert!(
        !saw_registry_req.load(std::sync::atomic::Ordering::SeqCst),
        "client must negotiate browserRegistryV1 before sending requests to an older daemon"
    );
    drop(client);
    old_task.await.unwrap();
}
