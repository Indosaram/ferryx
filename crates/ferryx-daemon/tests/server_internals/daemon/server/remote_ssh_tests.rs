//! Persistence and restore of sessions that run through the remote helper bridge. New SSH panes
//! open on the target's own daemon (`ssh::daemon_route`); only these persisted helper sessions
//! still need the bridge, until their PTY ends.
use super::*;

const PERSISTENCE_CHILD: &str = "FERRYX_REMOTE_PERSISTENCE_CHILD";
const PERSISTENCE_PARTIAL: &str = "FERRYX_REMOTE_PERSISTENCE_PARTIAL";

/// Child half of [`remote_persistence_migrates_out_of_volatile_runtime_dir`].
///
/// Runs in its own process because it has to point `FERRYX_RUNTIME_DIR` at a fake
/// runtime directory, and that resolution is process-global.
#[tokio::test]
async fn remote_persistence_migration_child() {
    let Some(root) = std::env::var_os(PERSISTENCE_CHILD) else {
        return;
    };
    let root = PathBuf::from(root);
    let legacy_dir = crate::daemon::get_runtime_dir();
    assert_eq!(
        legacy_dir,
        root.join("runtime"),
        "child runs with a fake runtime dir"
    );
    std::fs::create_dir_all(&legacy_dir).unwrap();
    let descriptor = serde_json::json!({
        "backendSessionId": "migrated-remote-session",
        "target": {"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"migrated-target"},
        "config": {"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId": "migrated-request",
        "remoteCursor": "11",
        "cols": 80,
        "rows": 24
    });
    std::fs::write(
        legacy_dir.join("remote_sessions.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "timestamp": 0,
            "activeWorkspaceId": "",
            "workspaces": {},
            "remoteSessions": [{"descriptor": descriptor, "metadata": null}]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(legacy_dir.join("paired_descriptors.json"), b"{}").unwrap();

    let isolated = root.join("durable");
    std::fs::create_dir_all(&isolated).unwrap();
    let durable = isolated.join("remote_sessions.json");
    if std::env::var_os(PERSISTENCE_PARTIAL).is_some() {
        // Leftover from an interrupted earlier migration: an unparseable tail that
        // must not suppress re-migration (the reboot-volatile source may be gone).
        std::fs::write(&durable, b"{\"version\":3,\"timestamp\":0,\"activeWorkspa").unwrap();
    } else {
        assert!(!durable.exists(), "durable location starts empty");
    }
    let daemon =
        DaemonServer::new_with_paths(Some(isolated.join("config")), Some(isolated.join("auth")));
    daemon
        .restore_remote_sessions_at(durable.clone())
        .await
        .unwrap();

    assert!(
        durable.is_file(),
        "legacy remote_sessions.json must be migrated to the durable path"
    );
    serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&durable).unwrap())
        .expect("migrated durable snapshot must parse");
    assert!(
        isolated.join("paired_descriptors.json").is_file(),
        "paired descriptors must be migrated alongside remote sessions"
    );
    assert!(
        legacy_dir.join("remote_sessions.json").is_file(),
        "migration copies; a draining predecessor still reads the legacy file"
    );
    let details = daemon
        .terminal_service
        .remote()
        .details("migrated-remote-session")
        .expect("migrated descriptor restored into the remote runtime");
    assert_eq!(
        details.state,
        crate::terminal::remote::RemoteConnectionState::Reconnecting
    );
    assert_eq!(
        details.descriptor.target.backend_session_id,
        "migrated-target"
    );
}

/// An unparseable leftover (e.g. from an interrupted earlier migration) must not
/// suppress re-migration: after a reboot the volatile source may be all that is left.
#[tokio::test]
async fn remote_persistence_migration_recovers_from_partial_durable_file() {
    let root = tempfile::tempdir().unwrap();
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::server::remote_ssh_tests::remote_persistence_migration_child",
                "--nocapture",
            ])
            .env(PERSISTENCE_CHILD, root.path())
            .env("FERRYX_RUNTIME_DIR", root.path().join("runtime"))
            .env("FERRYX_DATA_DIR", root.path().join("data"))
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .env(PERSISTENCE_PARTIAL, "1")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("bounded child test")
    .unwrap();
    assert!(
        output.status.success(),
        "child stdout:\n{}\nchild stderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The `/tmp` runtime dir is wiped on reboot, so remote descriptors persisted there vanished
/// while the host-side helper daemons survived. Persistence must move to the durable
/// identity directory, migrating whatever the previous location still holds.
#[tokio::test]
async fn remote_persistence_migrates_out_of_volatile_runtime_dir() {
    let root = tempfile::tempdir().unwrap();
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::server::remote_ssh_tests::remote_persistence_migration_child",
                "--nocapture",
            ])
            .env(PERSISTENCE_CHILD, root.path())
            .env("FERRYX_RUNTIME_DIR", root.path().join("runtime"))
            .env("FERRYX_DATA_DIR", root.path().join("data"))
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("bounded child test")
    .unwrap();
    assert!(
        output.status.success(),
        "child stdout:\n{}\nchild stderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn regression_handover_2_restore_remote_sessions_skips_invalid_record_and_keeps_valid() {
    let dir = tempfile::tempdir().unwrap();
    let durable = dir.path().join("remote_sessions.json");

    let invalid_desc = serde_json::json!({
        "backendSessionId": "invalid-remote-session",
        "target": {"hostId":"mismatched-host","ownerId":"owner","epoch":"1","backendSessionId":"target1"},
        "config": {"host":{"id":"host1","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId": "req-invalid",
        "remoteCursor": "1",
        "cols": 80,
        "rows": 24
    });

    let valid_desc = serde_json::json!({
        "backendSessionId": "valid-remote-session",
        "target": {"hostId":"host2","ownerId":"owner","epoch":"1","backendSessionId":"target2"},
        "config": {"host":{"id":"host2","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:efgh","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId": "req-valid",
        "remoteCursor": "2",
        "cols": 80,
        "rows": 24
    });

    std::fs::write(
        &durable,
        serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "timestamp": 0,
            "activeWorkspaceId": "",
            "workspaces": {},
            "remoteSessions": [
                {"descriptor": invalid_desc, "metadata": null},
                {"descriptor": valid_desc, "metadata": null}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let daemon = DaemonServer::new();
    let res = daemon.restore_remote_sessions_at(durable).await;
    assert!(
        res.is_ok(),
        "restore_remote_sessions_at should not fail the entire restore: {res:?}"
    );
    assert!(
        daemon
            .terminal_service
            .remote()
            .contains("valid-remote-session"),
        "the valid remote session following an invalid one must be restored"
    );
    assert!(
        !daemon
            .terminal_service
            .remote()
            .contains("invalid-remote-session"),
        "the invalid remote session must not be present"
    );
}

#[tokio::test]
async fn regression_daemon_remote_spawn_5_session_is_live_false_for_expired_remote_session() {
    let dir = tempfile::tempdir().unwrap();
    let durable = dir.path().join("remote_sessions.json");

    let desc = serde_json::json!({
        "backendSessionId": "expired-remote-session",
        "target": {"hostId":"host-exp","ownerId":"owner","epoch":"1","backendSessionId":"target-exp"},
        "config": {"host":{"id":"host-exp","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:exp","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId": "req-exp",
        "remoteCursor": "1",
        "cols": 80,
        "rows": 24
    });

    std::fs::write(
        &durable,
        serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "timestamp": 0,
            "activeWorkspaceId": "",
            "workspaces": {},
            "remoteSessions": [{"descriptor": desc, "metadata": null}]
        }))
        .unwrap(),
    )
    .unwrap();

    let daemon = DaemonServer::new();
    daemon.restore_remote_sessions_at(durable).await.unwrap();
    assert!(daemon
        .session_service
        .session_is_live("expired-remote-session"));

    let entry = daemon
        .terminal_service
        .remote()
        .entry_for_test("expired-remote-session")
        .unwrap();
    {
        let mut s = entry.state.lock();
        s.details.state = crate::terminal::remote::RemoteConnectionState::Expired;
    }
    assert!(
        !daemon
            .session_service
            .session_is_live("expired-remote-session"),
        "session_is_live must return false for an Expired remote session"
    );
}

#[tokio::test]
async fn regression_daemon_remote_spawn_3_close_with_unreachable_host_forgets_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let durable = dir.path().join("remote_sessions.json");
    // Nothing listens on 127.0.0.1:1, so the target can never be reached to stop it.
    let desc = serde_json::json!({
        "backendSessionId": "unreachable-remote-session",
        "target": {"hostId":"host-down","ownerId":"owner","epoch":"1","backendSessionId":"target-down"},
        "config": {"host":{"id":"host-down","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:down","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId": "req-down",
        "remoteCursor": "1",
        "cols": 80,
        "rows": 24
    });
    std::fs::write(
        &durable,
        serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "timestamp": 0,
            "activeWorkspaceId": "",
            "workspaces": {},
            "remoteSessions": [{"descriptor": desc, "metadata": null}]
        }))
        .unwrap(),
    )
    .unwrap();

    let daemon = DaemonServer::new();
    daemon.restore_remote_sessions_at(durable).await.unwrap();
    let session_id = "unreachable-remote-session";
    assert!(daemon.session_router.is_local_session(session_id));

    let closed = daemon.handle_close(session_id).await;
    assert!(
        closed.is_err(),
        "an unreachable target cannot be confirmed stopped"
    );
    assert!(
        !daemon.terminal_service.remote().contains(session_id),
        "a closed remote session must not stay in the runtime (and be restored and redialed)"
    );
    assert!(
        !daemon.session_router.is_local_session(session_id),
        "a closed remote session must release its daemon-side ownership"
    );
    // The pane can always be closed: a repeated close finds nothing left to stop.
    daemon.handle_close(session_id).await.unwrap();
}

fn synthetic_remote_session_entry(id: &str, terminal: bool) -> serde_json::Value {
    let desc = serde_json::json!({
        "backendSessionId": id,
        "target": {
            "hostId": "host-batch",
            "ownerId": "owner",
            "epoch": "1",
            "backendSessionId": format!("target-{id}")
        },
        "config": {
            "host": {
                "id": "host-batch",
                "label": "host",
                "hostname": "127.0.0.1",
                "port": 1,
                "source": "manual",
                "authMethod": "agent"
            },
            "environment": {
                "platform": "posix",
                "executor": "sh",
                "version": "test",
                "home": "/tmp",
                "temp": "/tmp",
                "git": true
            },
            "helper": { "executable": "/helper", "root": "/root" },
            "projectId": "ssh:batch",
            "projectPath": "/project",
            "worktree": null,
            "agentIdentity": null
        },
        "clientRequestId": format!("req-{id}"),
        "remoteCursor": "1",
        "cols": 80,
        "rows": 24
    });
    serde_json::json!({
        "descriptor": desc,
        "metadata": null,
        "terminal": terminal
    })
}

/// Such a session has no recovery evidence, which is where other sessions repeat the epoch.
#[tokio::test]
async fn a_restored_ssh_session_is_described_with_the_epoch_of_this_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let durable = dir.path().join("remote_sessions.json");
    let saved = serde_json::json!({
        "version": 3, "timestamp": 0, "activeWorkspaceId": "", "workspaces": {},
        "remoteSessions": [synthetic_remote_session_entry("ssh-session", false)]
    });
    std::fs::write(&durable, saved.to_string()).unwrap();
    let daemon = DaemonServer::new();
    daemon.restore_remote_sessions_at(durable).await.unwrap();
    let described = daemon.describe_session_identity("ssh-session").await;
    let DaemonResponse::DescribeSessionOk {
        session,
        daemon_epoch,
    } = described
    else {
        panic!("the session is described: {described:?}");
    };
    assert_eq!(session.recovery_authority, None);
    assert_eq!(daemon_epoch, Some(daemon.epoch().to_string()));
}

#[tokio::test]
async fn restore_remote_sessions_batch_prunes_stale_terminal_records_and_preserves_live_ones() {
    let dir = tempfile::tempdir().unwrap();
    let durable = dir.path().join("remote_sessions.json");

    let mut entries = Vec::with_capacity(503);
    for i in 0..500 {
        entries.push(synthetic_remote_session_entry(
            &format!("stale-terminal-{i:04}"),
            true,
        ));
    }
    for i in 0..3 {
        entries.push(synthetic_remote_session_entry(
            &format!("live-session-{i}"),
            false,
        ));
    }

    std::fs::write(
        &durable,
        serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "timestamp": 0,
            "activeWorkspaceId": "",
            "workspaces": {},
            "remoteSessions": entries
        }))
        .unwrap(),
    )
    .unwrap();

    let daemon = DaemonServer::new();
    daemon
        .restore_remote_sessions_at(durable.clone())
        .await
        .unwrap();

    // All 3 live sessions must be restored; none of the 500 terminal sessions may be live.
    for i in 0..3 {
        let live_id = format!("live-session-{i}");
        assert!(
            daemon.terminal_service.remote().contains(&live_id),
            "live session {live_id} must be restored"
        );
    }
    assert!(
        !daemon
            .terminal_service
            .remote()
            .contains("stale-terminal-0000"),
        "terminal session must not be restored as live"
    );

    // Persisted snapshot on disk must retain exactly the 3 live sessions and 0 terminal sessions.
    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&durable).unwrap()).unwrap();
    let remaining = persisted["remoteSessions"].as_array().unwrap();
    assert_eq!(remaining.len(), 3, "only the 3 live records must remain");
    let remaining_ids: Vec<&str> = remaining
        .iter()
        .filter_map(|v| v["descriptor"]["backendSessionId"].as_str())
        .collect();
    assert_eq!(
        remaining_ids,
        vec!["live-session-0", "live-session-1", "live-session-2"]
    );
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_10wh_restore_500_terminal_remote_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let durable = dir.path().join("remote_sessions.json");

    let mut entries = Vec::with_capacity(503);
    for i in 0..500 {
        entries.push(synthetic_remote_session_entry(
            &format!("bench-terminal-{i:04}"),
            true,
        ));
    }
    for i in 0..3 {
        entries.push(synthetic_remote_session_entry(
            &format!("bench-live-{i}"),
            false,
        ));
    }
    std::fs::write(
        &durable,
        serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "timestamp": 0,
            "activeWorkspaceId": "",
            "workspaces": {},
            "remoteSessions": entries
        }))
        .unwrap(),
    )
    .unwrap();

    let daemon = DaemonServer::new();
    let start = std::time::Instant::now();
    daemon
        .restore_remote_sessions_at(durable.clone())
        .await
        .unwrap();
    let elapsed = start.elapsed();

    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&durable).unwrap()).unwrap();
    assert_eq!(persisted["remoteSessions"].as_array().unwrap().len(), 3);
    println!(
        "10WH_BENCH restore_remote_sessions_batch terminal_count=500 live_count=3 elapsed_ms={:.3}",
        elapsed.as_secs_f64() * 1000.0
    );
}
