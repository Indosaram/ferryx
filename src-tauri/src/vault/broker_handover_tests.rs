//! Daemon handover integration test for vault broker drain, abort rollback, and capability sync.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::presence::{Presence, ScriptedPresence};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::daemon::server::DaemonServer;
use crate::vault::{VaultBrokerErrorCode, VaultBrokerHost, VAULT_BROKER_CAPABILITY};

fn isolated(name: &str) -> (PathBuf, PathBuf) {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (name, std::process::id(), std::thread::current().id()).hash(&mut hasher);
    let root = std::env::temp_dir().join(format!("fxv-{:016x}", hasher.finish()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    let runtime = root.join("runtime");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    (home, runtime)
}

fn scripted() -> Arc<dyn Presence> {
    Arc::new(ScriptedPresence::new(Vec::new()))
}

fn memory_identity() -> Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync> {
    Arc::new(keyferryx_core::identity::MemoryStore::default())
}

async fn start_with_identity(
    home: &Path,
    runtime: &Path,
    identity: Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync>,
) -> VaultBrokerHost {
    VaultBrokerHost::start_in_with_identity(
        home.to_path_buf(),
        runtime.to_path_buf(),
        scripted(),
        Duration::ZERO,
        identity,
    )
    .await
}

// Owner control is admitted only for a connection whose peer the kernel names, which this
// test proves through a unix socket pair.
#[tokio::test]
async fn daemon_handover_commit_and_abort_paths_manage_vault_broker_and_capability() {
    async fn exchange(server: &Arc<DaemonServer>, request: DaemonRequest) -> DaemonResponse {
        // A real socket pair, so the kernel names this test process as the peer. `VaultOwnerV1`
        // is owner control and is refused to a connection whose process cannot be identified,
        // which is what an in-process duplex is.
        let (client, server_side) = tokio::net::UnixStream::pair().unwrap();
        let handler = Arc::clone(server);
        let serving = tokio::spawn(async move { handler.handle_unix_client(server_side).await });
        let (read_half, mut write_half) = client.into_split();
        let mut frame = serde_json::to_value(&request).unwrap();
        if let (Some(token), serde_json::Value::Object(map)) =
            (server.transport_token(), &mut frame)
        {
            map.insert("token".into(), token.into());
        }
        let mut line = frame.to_string();
        line.push('\n');
        write_half.write_all(line.as_bytes()).await.unwrap();
        let mut reply = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            BufReader::new(read_half).read_line(&mut reply),
        )
        .await
        .expect("daemon handover request must answer promptly")
        .unwrap();
        drop(write_half);
        serving.abort();
        serde_json::from_str(reply.trim()).unwrap()
    }

    // Path 1: AbortHandover restarts a drained broker and restores vaultBrokerV1 + VaultOwnerV1.
    let abort_root = tempfile::tempdir().unwrap();
    let (abort_home, abort_runtime) = isolated("daemon-wire-abort");
    let abort_server = Arc::new(DaemonServer::new_with_paths(
        Some(abort_root.path().join("config")),
        Some(abort_root.path().join("auth")),
    ));
    let abort_host = start_with_identity(&abort_home, &abort_runtime, memory_identity()).await;
    abort_server.vault.publish(abort_host).await;
    let epoch = match exchange(&abort_server, DaemonRequest::VaultStatusV1).await {
        DaemonResponse::VaultStatusV1Ok { status } => {
            assert!(status.ready);
            status.writer_epoch
        }
        other => panic!("expected VaultStatusV1Ok, got {other:?}"),
    };
    match exchange(&abort_server, DaemonRequest::GetCapabilities).await {
        DaemonResponse::CapabilitiesOk { capabilities } => {
            assert!(
                capabilities.iter().any(|c| c == VAULT_BROKER_CAPABILITY),
                "ready broker must advertise {VAULT_BROKER_CAPABILITY}: {capabilities:?}"
            );
        }
        other => panic!("expected CapabilitiesOk, got {other:?}"),
    }

    abort_server
        .handover_manager
        .force_prepared_for_test(abort_root.path().join("legacy-abort.sock"));
    abort_server.handover_manager.set_retirement_action(|| {});
    abort_server.vault.drain_for_handover().await;

    match exchange(&abort_server, DaemonRequest::GetCapabilities).await {
        DaemonResponse::CapabilitiesOk { capabilities } => {
            assert!(
                !capabilities.iter().any(|c| c == VAULT_BROKER_CAPABILITY),
                "drained broker must not advertise {VAULT_BROKER_CAPABILITY}: {capabilities:?}"
            );
        }
        other => panic!("expected CapabilitiesOk, got {other:?}"),
    }

    assert!(matches!(
        exchange(&abort_server, DaemonRequest::AbortHandover).await,
        DaemonResponse::AbortHandoverOk
    ));
    match exchange(&abort_server, DaemonRequest::VaultStatusV1).await {
        DaemonResponse::VaultStatusV1Ok { status } => {
            assert!(
                status.ready,
                "AbortHandover must restart the vault broker: {status:?}"
            );
            assert_eq!(status.code, None);
            assert_eq!(status.writer_epoch, epoch + 1);
        }
        other => panic!("expected VaultStatusV1Ok, got {other:?}"),
    }
    match exchange(&abort_server, DaemonRequest::GetCapabilities).await {
        DaemonResponse::CapabilitiesOk { capabilities } => {
            assert!(
                capabilities.iter().any(|c| c == VAULT_BROKER_CAPABILITY),
                "AbortHandover must restore {VAULT_BROKER_CAPABILITY}: {capabilities:?}"
            );
        }
        other => panic!("expected CapabilitiesOk, got {other:?}"),
    }
    match exchange(
        &abort_server,
        DaemonRequest::VaultOwnerV1 {
            op: serde_json::json!({ "method": "audit.verify", "params": {} }),
        },
    )
    .await
    {
        DaemonResponse::VaultOwnerV1Ok { result } => {
            assert!(
                result["entries"].as_u64().unwrap_or(0) >= 2,
                "VaultOwnerV1 must work after AbortHandover: {result}"
            );
        }
        other => panic!("expected VaultOwnerV1Ok, got {other:?}"),
    }
    abort_server.vault.stop().await;

    // Path 2: CommitHandover drains the broker and releases broker.lock for the successor.
    let commit_root = tempfile::tempdir().unwrap();
    let (commit_home, commit_runtime) = isolated("daemon-wire-commit");
    let commit_identity = memory_identity();
    let commit_server = Arc::new(DaemonServer::new_with_paths(
        Some(commit_root.path().join("config")),
        Some(commit_root.path().join("auth")),
    ));
    let commit_host =
        start_with_identity(&commit_home, &commit_runtime, Arc::clone(&commit_identity)).await;
    commit_server.vault.publish(commit_host).await;
    let commit_epoch = commit_server.vault.status().writer_epoch;
    commit_server
        .handover_manager
        .force_prepared_for_test(commit_root.path().join("legacy-commit.sock"));
    commit_server.handover_manager.set_retirement_action(|| {});

    assert!(matches!(
        exchange(
            &commit_server,
            DaemonRequest::CommitHandover {
                legacy_socket_path: None,
            },
        )
        .await,
        DaemonResponse::CommitHandoverOk
    ));
    assert!(!commit_server.vault.is_ready());
    assert_eq!(
        commit_server.vault.status().code,
        Some(VaultBrokerErrorCode::BrokerUnavailable)
    );
    let mut successor = start_with_identity(&commit_home, &commit_runtime, commit_identity).await;
    assert!(successor.status().ready, "{:?}", successor.status());
    assert_eq!(successor.status().writer_epoch, commit_epoch + 1);
    successor.stop().await.unwrap();
}
