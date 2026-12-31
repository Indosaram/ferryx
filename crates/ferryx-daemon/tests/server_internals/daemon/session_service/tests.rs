use super::*;

/// Held, contended, timed-out and abandoned gates all leave the map empty once their creates
/// are done; a gate another create still waits on survives the holder's release.
#[tokio::test]
async fn split_admission_evicts_each_gate_after_its_last_create() {
    let admission = SplitAdmission::default();
    for cycle in 0..1_000 {
        let workspace = format!("ws-{}", cycle % 3);
        let holder = admission.gate(&workspace);
        let waiter = admission.gate(&workspace);
        let held = holder.lock().await;
        assert!(
            tokio::time::timeout(Duration::ZERO, waiter.lock())
                .await
                .is_err(),
            "the gate admits one create at a time"
        );
        if cycle % 2 == 0 {
            drop(waiter);
            drop(held);
            drop(holder);
        } else {
            drop(held);
            drop(holder);
            assert_eq!(admission.len(), 1, "a waiting create keeps its gate");
            drop(waiter.lock().await);
            drop(waiter);
        }
        assert_eq!(admission.len(), 0);
    }
    drop(admission.gate("never-locked"));
    assert_eq!(admission.len(), 0);
}

/// The last two handles of a gate dropped on two threads at once, one of them under a held
/// owned guard, still evict the entry: neither may read the other as alive once both are gone.
#[tokio::test]
async fn split_admission_evicts_when_last_handles_drop_concurrently() {
    let admission = SplitAdmission::default();
    for cycle in 0..2_000 {
        let owned = admission.gate("ws");
        let plain = admission.gate("ws");
        let (owned, held) = if cycle % 2 == 0 {
            (None, Some(owned.lock_owned().await))
        } else {
            (Some(owned), None)
        };
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                drop(held);
                drop(owned);
            });
            scope.spawn(|| {
                barrier.wait();
                drop(plain);
            });
        });
        assert_eq!(
            admission.len(),
            0,
            "cycle {cycle} left an empty gate behind"
        );
    }
}

#[test]
fn remote_snapshot_lock_creates_missing_parents_and_names_failed_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing/nested/remote.lock");
    let lock = RemoteSnapshotFileLock::acquire(&path).unwrap();
    assert!(path.is_file());
    drop(lock);
    let blocked = dir.path().join("file");
    std::fs::write(&blocked, b"not a directory").unwrap();
    let path = blocked.join("remote.lock");
    let error = match RemoteSnapshotFileLock::acquire(&path) {
        Ok(_) => panic!("a file cannot be a parent directory"),
        Err(error) => error,
    };
    assert!(error.to_string().contains(&path.display().to_string()));
}

#[tokio::test]
async fn paired_metadata_retention_ends_on_real_close_and_never_retains_an_unbacked_id() {
    use crate::remote::server::machine_input_fixture::Fixture;
    use futures_util::FutureExt;
    let fixture = Fixture::new().await;
    let result = std::panic::AssertUnwindSafe(async {
        let source = fixture.create().await;
        let service = fixture.owner.session_service();
        let terminal = fixture.owner.terminal_service();
        let mut proxy = Proxy::new(
            Descriptor {
                host_id: "https://metadata.invalid".into(),
                generation: Epoch(1),
                target: RemoteTerminalTarget {
                    machine_id: "metadata".into(),
                    daemon_epoch: Epoch(1),
                    session_id: uuid::Uuid::new_v4().to_string(),
                },
                after_sequence: None,
            },
            terminal.output_hub().clone(),
        )
        .unwrap();
        proxy.recovery_failed(&crate::paired_host::client::ClientError::local(
            "PERMISSION_DENIED",
        ));
        let id = terminal.paired().install(proxy).unwrap();
        let source_id = source["target"]["sessionId"].as_str().unwrap();
        service.retain_paired_metadata_for_test(source_id, &id);
        service.record_desktop_geometry(&id, 80, 24);
        assert!(service.session_metadata.read().contains_key(&id));
        let unbacked = "daemon-session:unbacked";
        service.retain_paired_metadata_for_test(source_id, unbacked);
        assert!(!service.session_metadata.read().contains_key(unbacked));
        service.handle_close(&id).await.unwrap();
        assert!(terminal.paired().recovery_outcome(&id).is_none());
        assert!(!service.session_metadata.read().contains_key(&id));
        assert!(service.desktop_geometry(&id).is_none());
    })
    .catch_unwind()
    .await;
    fixture.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn spawn_failures_are_classified_not_all_invalid() {
    use crate::scoped_contracts::ScopeErrorCode;
    let wire = |error| classify_spawn_failure(error);
    let draining = wire(SpawnError::Other(SPAWN_REFUSED_DRAINING.into()));
    assert_eq!(
        (draining.code, draining.wire),
        (ScopeErrorCode::InventoryIncomplete, "DAEMON_DRAINING")
    );
    let handover = wire(SpawnError::Other(SPAWN_REFUSED_HANDOVER.into()));
    assert_eq!(handover.wire, "HANDOVER_BUSY");
    // Role pane refusals and the vault-off mark refusal keep their typed codes; on 4f796d862
    // they all read INVALID_REQUEST on the agent-control route.
    let custom = |code: &str| {
        wire(SpawnError::Structured(
            ferryx_foundation::ipc_error::IpcError::new(
                ferryx_foundation::ipc_error::IpcErrorCode::Custom(code.into()),
                "refused",
            ),
        ))
    };
    use ferryx_foundation::role_pane_codes as role;
    let hub_only = custom(role::ROLE_PANE_HUB_ONLY);
    assert_eq!(
        (hub_only.code, hub_only.wire),
        (ScopeErrorCode::Forbidden, role::ROLE_PANE_HUB_ONLY)
    );
    for code in [
        role::ROLE_PANE_STANDBY,
        role::ROLE_PANE_SURVIVOR,
        role::ROLE_PANE_CLAIMED,
        role::ROLE_PANE_BACKOFF,
        role::ROLE_PANE_UNKNOWN_EXIT,
        crate::terminal::pty::VAULT_OFF_UNMARKABLE,
    ] {
        assert_eq!(custom(code).wire, code);
    }
    let reused = wire(SpawnError::Other(format!(
        "clientRequestId 'r' {SPAWN_REQUEST_REUSED}"
    )));
    assert_eq!(
        (reused.code, reused.wire),
        (ScopeErrorCode::RequestConflict, "REQUEST_CONFLICT")
    );
    assert_eq!(
        wire(SpawnError::Other("REQUEST_CONFLICT".into())).wire,
        "REQUEST_CONFLICT"
    );
    let retiring = wire(SpawnError::Structured(
        ferryx_foundation::ipc_error::IpcError::new(
            ferryx_foundation::ipc_error::IpcErrorCode::DaemonRetiring,
            "retiring",
        ),
    ));
    assert_eq!(retiring.wire, "DAEMON_RETIRING");
    assert_eq!(
        wire(SpawnError::Other("TIMEOUT".into())).code,
        ScopeErrorCode::Timeout
    );
    assert_eq!(
        wire(SpawnError::Other("CWD does not exist: /x".into())).wire,
        "INVALID_REQUEST"
    );
    assert_eq!(
        wire(SpawnError::Other("the pty would not open".into())).wire,
        "SPAWN_FAILED"
    );
}
use crate::daemon::server::DaemonServer;
use crate::remote::machine_protocol::RemoteTerminalTarget;
use crate::scoped_contracts::Epoch;
use crate::terminal::output_hub::TerminalOutputHub;
use crate::terminal::paired_daemon::{Descriptor, Proxy};

#[tokio::test]
async fn local_split_reliability_conflicting_fingerprint_reuse_is_rejected_without_creating_a_session(
) {
    let server = DaemonServer::new();
    let service = server.session_service();
    let request_id = "conflict-fingerprint-request";
    let epoch = 7u64;

    let requests_dir = service.split_root().join("requests");
    let key = DaemonSessionService::split_key(request_id, epoch);
    let seeded = crate::daemon::split_journal::SplitJournalEntry {
        request_id: key.clone(),
        fingerprint: "fingerprint-from-a-different-parameter-set".to_string(),
        expires_at_unix_ms: 0,
        session_id: None,
        cancel_requested: false,
        tombstone: false,
        outcome: None,
    };
    crate::daemon::split_journal::SplitJournal::open(&requests_dir)
        .expect("open the requests journal")
        .upsert(&seeded)
        .expect("seed the conflicting record");

    let envelope = crate::daemon::protocol::LocalSplitEnvelope {
        origin_epoch: epoch,
        expires_at_unix_ms: 0,
        remaining_ms: 5_000,
    };
    let error = service
        .create_split(
            request_id,
            "ws-conflict-fingerprint",
            SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
            envelope,
            epoch,
        )
        .await
        .expect_err("a reused request identity with different parameters must be rejected");

    assert_eq!(
        error.code,
        ferryx_foundation::ipc_error::IpcErrorCode::SpawnRequestConflict
    );
    assert_eq!(
        service.split_admission.len(),
        0,
        "a finished create must release its gate"
    );
}

/// The paired describe branch must report the proxy actor's own incarnation, because the
/// attach fence in `ipc/terminal.rs` proves identity by comparing exactly that value with the
/// binding's. Reporting `None` (the previous behaviour) made remote/paired attach impossible:
/// every attach was rejected with `Attach binding incarnation cannot be proven`.
#[tokio::test]
async fn paired_describe_reports_the_incarnation_the_attach_fence_proves() {
    let server = DaemonServer::new();
    let descriptor = Descriptor {
        host_id: "https://relay.example.com".into(),
        generation: Epoch(1),
        target: RemoteTerminalTarget {
            machine_id: "describe-incarnation-machine".into(),
            daemon_epoch: Epoch(10),
            session_id: "describe-incarnation-session".into(),
        },
        after_sequence: None,
    };
    let proxy =
        Proxy::new(descriptor, Arc::new(TerminalOutputHub::new(32))).expect("proxy construction");
    let session_id = server
        .terminal_service()
        .paired()
        .install(proxy)
        .expect("install paired proxy");

    let describe =
        |session_id: &str| match server.session_service().handle_describe_session(session_id) {
            DaemonResponse::DescribeSessionOk { session, .. } => session,
            other => panic!("a paired session must describe: {other:?}"),
        };

    let first = describe(&session_id);
    let incarnation = first
        .incarnation
        .clone()
        .expect("a paired describe must report an incarnation");
    assert!(
        !incarnation.is_empty(),
        "an incarnation must be a real value"
    );
    assert_eq!(
        first.target_epoch.as_deref(),
        Some("10"),
        "a paired describe names the epoch its pane binding must carry"
    );
    assert_eq!(
        Some(incarnation.clone()),
        server
            .terminal_service()
            .paired()
            .session_incarnation(&session_id),
        "the reported incarnation must be the proxy actor's own identity"
    );

    // Stable for the session's lifetime: a second describe answers the same identity, so the
    // binding the frontend persisted from the attach response keeps proving identity.
    assert_eq!(
        describe(&session_id).incarnation,
        Some(incarnation),
        "the incarnation must not change while the actor owns the session"
    );

    // Once the actor is gone the branch reports no incarnation, so a stale binding cannot pass
    // the fence and the caller must reattach and re-bind.
    server
        .terminal_service()
        .paired()
        .force_reap_owner(&session_id);
    assert_eq!(
        describe(&session_id).incarnation,
        None,
        "a session with no live proxy actor must not report an incarnation"
    );
}

#[tokio::test]
async fn regression_local_pty_create_2_subdirectory_spawn_preserves_worktree_root() {
    let server = Arc::new(crate::daemon::server::DaemonServer::new());
    let repo = tempfile::tempdir().unwrap();
    let _ = std::process::Command::new("git")
        .args(["init"])
        .current_dir(repo.path())
        .output();
    let sub = repo.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "req-sub-cwd",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: Some(sub.to_str().unwrap().to_string()),
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await
        .unwrap();

    let session = server.terminal_service.get_session(&session_id).unwrap();
    let canonical_repo = std::fs::canonicalize(repo.path()).unwrap();
    assert_eq!(
        session.worktree_path(),
        Some(canonical_repo),
        "session worktree_path must be the workspace root, not the subdirectory"
    );
    let _ = server.handle_close(&session_id).await;
}

#[test]
fn durable_remote_session_checkpoint_key_ignores_remote_cursor_advances() {
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(serde_json::json!({
            "backendSessionId": "s1",
            "target": {"hostId": "h", "ownerId": "o", "epoch": "1", "backendSessionId": "t1"},
            "config": {
                "host": {"id": "h", "label": "h", "hostname": "127.0.0.1", "port": 22, "source": "manual", "authMethod": "agent"},
                "environment": {"platform": "posix", "executor": "sh", "version": "1", "home": "/tmp", "temp": "/tmp", "git": true},
                "helper": {"executable": "/bin/true", "root": "/tmp"},
                "projectId": "ssh:1",
                "projectPath": "/tmp",
                "worktree": null,
                "agentIdentity": null
            },
            "clientRequestId": "req-1",
            "remoteCursor": "10",
            "cols": 80,
            "rows": 24
        })).unwrap();
    let a = DurableRemoteSession {
        descriptor: descriptor.clone(),
        metadata: None,
        terminal: false,
    };
    let mut moved_cursor = a.clone();
    moved_cursor.descriptor.remote_cursor = crate::ssh::bridge::RemoteCursor(999_999);
    assert!(a.checkpoint_key() == moved_cursor.checkpoint_key());
    let mut resized = a.clone();
    resized.descriptor.cols = 120;
    assert!(a.checkpoint_key() != resized.checkpoint_key());
}

/// A server with `workspaces` registered workspaces whose panes idle in `sleep`, and whose
/// local spawns run `hook` in the spawn worker right before the PTY fork.
#[cfg(unix)]
async fn spawn_admission_server(
    workspaces: usize,
    hook: LocalSpawnHook,
) -> (
    Arc<crate::daemon::server::DaemonServer>,
    Vec<tempfile::TempDir>,
) {
    let server = Arc::new(crate::daemon::server::DaemonServer::new());
    let mut repos = Vec::new();
    for index in 0..workspaces {
        let repo = tempfile::tempdir().unwrap();
        let _ = std::process::Command::new("git")
            .arg("init")
            .current_dir(repo.path())
            .output();
        server
            .handle_register_workspace(&format!("admission-{index}"), repo.path().to_str().unwrap())
            .unwrap();
        repos.push(repo);
    }
    let mut command = portable_pty::CommandBuilder::new("/bin/sleep");
    command.arg("60");
    server.set_test_shell_command(command);
    *server.local_spawn_hook.lock() = Some(hook);
    // The login PATH is a one-time cost the daemon pays at boot, not part of a spawn.
    ferryx_foundation::blocking::run_blocking(|| {
        Ok(ferryx_scope::agent_discovery::search_paths().len())
    })
    .await
    .unwrap();
    (server, repos)
}

#[cfg(unix)]
fn shell_options() -> SpawnOptions {
    SpawnOptions {
        worktree: None,
        cwd: None,
        cols: 80,
        rows: 24,
        shell: None,
    }
}

#[cfg(unix)]
async fn close_all(server: &crate::daemon::server::DaemonServer, sessions: &[String]) {
    for session_id in sessions {
        server
            .handle_close(session_id)
            .await
            .map_err(|error| error.to_string())
            .unwrap();
    }
}

// Spawns into different workspaces fork in parallel; spawns into one workspace stay ordered.
// Proven by state, not wall-clock time: every fork waits until all four workspaces have a
// fork in flight, which only per-workspace admission can satisfy (the old global spawn lock
// admits one fork at a time, so the rendezvous times out), and no workspace ever has two.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawns_across_workspaces_are_admitted_per_workspace() {
    #[derive(Default)]
    struct Forks {
        in_flight: [usize; 4],
        entered: std::collections::HashSet<usize>,
        overlapped_in_workspace: bool,
        rendezvous_timed_out: bool,
    }
    let forks = Arc::new((
        parking_lot::Mutex::new(Forks::default()),
        parking_lot::Condvar::new(),
    ));
    let observed = Arc::clone(&forks);
    let hook: LocalSpawnHook = Arc::new(move |request: &str| {
        let index: usize = request
            .trim_start_matches("admission-request-")
            .parse()
            .unwrap();
        let workspace = index % 4;
        let (state, entered_all) = &*observed;
        let mut forks = state.lock();
        forks.in_flight[workspace] += 1;
        forks.overlapped_in_workspace |= forks.in_flight[workspace] > 1;
        forks.entered.insert(workspace);
        entered_all.notify_all();
        let waited = entered_all.wait_while_for(
            &mut forks,
            |forks| forks.entered.len() < 4,
            Duration::from_secs(10),
        );
        forks.rendezvous_timed_out |= waited.timed_out();
        forks.in_flight[workspace] -= 1;
        Ok(())
    });
    let (server, _repos) = spawn_admission_server(4, hook).await;
    let spawns: Vec<_> = (0..20)
        .map(|index| {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                server
                    .handle_spawn(
                        &format!("admission-request-{index}"),
                        &format!("admission-{}", index % 4),
                        shell_options(),
                        None,
                    )
                    .await
            })
        })
        .collect();
    let mut sessions = Vec::new();
    for spawn in spawns {
        sessions.push(spawn.await.unwrap().expect("spawn succeeds"));
    }
    let distinct: std::collections::HashSet<_> = sessions.iter().collect();
    assert_eq!(distinct.len(), 20, "every request gets its own session");
    assert_eq!(
        server.spawn_claims.in_flight(),
        0,
        "every claim is released"
    );
    let forks = forks.0.lock();
    assert!(
        !forks.rendezvous_timed_out,
        "forks in different workspaces never ran at the same time"
    );
    assert!(
        !forks.overlapped_in_workspace,
        "one fork in flight per workspace at most"
    );
    close_all(&server, &sessions).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicate_requests_yield_exactly_one_session() {
    let forks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&forks);
    let hook: LocalSpawnHook = Arc::new(move |_: &str| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        Ok(())
    });
    let (server, _repos) = spawn_admission_server(1, hook).await;
    let spawns: Vec<_> = (0..50)
        .map(|_| {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                server
                    .handle_spawn("admission-duplicate", "admission-0", shell_options(), None)
                    .await
            })
        })
        .collect();
    let mut sessions = Vec::new();
    for spawn in spawns {
        sessions.push(
            spawn
                .await
                .unwrap()
                .expect("a duplicate replays the first session"),
        );
    }
    sessions.dedup();
    assert_eq!(sessions.len(), 1, "50 duplicates must share one session");
    assert_eq!(
        forks.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only one PTY is forked"
    );
    assert_eq!(server.terminal_service.list_sessions().len(), 1);
    assert_eq!(
        server
            .session_metadata
            .read()
            .sessions_for_request("admission-duplicate")
            .len(),
        1
    );
    assert_eq!(server.spawn_claims.in_flight(), 0);
    close_all(&server, &sessions).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_spawn_releases_its_claim_and_a_retry_succeeds() {
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_once = Arc::clone(&failed);
    let hook: LocalSpawnHook = Arc::new(move |request: &str| {
        if request == "admission-retry"
            && !fail_once.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Err("injected spawn failure".into());
        }
        Ok(())
    });
    let (server, _repos) = spawn_admission_server(1, hook).await;
    let error = server
        .handle_spawn("admission-retry", "admission-0", shell_options(), None)
        .await
        .expect_err("the injected failure surfaces");
    assert!(
        error.to_string().contains("injected spawn failure"),
        "{error}"
    );
    assert_eq!(
        server.spawn_claims.in_flight(),
        0,
        "the failed spawn released its claim"
    );
    assert!(server
        .session_metadata
        .read()
        .sessions_for_request("admission-retry")
        .is_empty());
    let retried = server
        .handle_spawn("admission-retry", "admission-0", shell_options(), None)
        .await
        .expect("a retry after the failure succeeds");
    assert!(failed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        server.terminal_service.list_sessions(),
        vec![retried.clone()]
    );
    close_all(&server, &[retried]).await;
}

/// Counts forks and makes each one take `delay`.
#[cfg(unix)]
fn counting_hook(delay: Duration) -> (LocalSpawnHook, Arc<std::sync::atomic::AtomicUsize>) {
    let forks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&forks);
    let hook: LocalSpawnHook = Arc::new(move |_: &str| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(delay);
        Ok(())
    });
    (hook, forks)
}

// A restore into one workspace queues on its admission gate for as long as the queue takes;
// 48 forks of 250 ms are 12 s, past every per-spawn budget, and none of them may time out.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_restore_into_one_workspace_queues_without_timing_out() {
    let (hook, forks) = counting_hook(Duration::from_millis(250));
    let (server, _repos) = spawn_admission_server(1, hook).await;
    let spawns: Vec<_> = (0..48)
        .map(|index| {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                server
                    .handle_spawn(
                        &format!("restore-{index}"),
                        "admission-0",
                        shell_options(),
                        None,
                    )
                    .await
            })
        })
        .collect();
    let (mut sessions, mut errors) = (Vec::new(), Vec::new());
    for spawn in spawns {
        match spawn.await.unwrap() {
            Ok(session_id) => sessions.push(session_id),
            Err(error) => errors.push(error.to_string()),
        }
    }
    close_all(&server, &sessions).await;
    assert!(
        errors.is_empty(),
        "{} of 48 spawns failed: {:?}",
        errors.len(),
        errors.first()
    );
    assert_eq!(forks.load(std::sync::atomic::Ordering::SeqCst), 48);
    assert_eq!(server.spawn_claims.in_flight(), 0);
}

// The same request id sent into four workspaces at once: the claim makes the three late ones
// wait for the first to publish, so they are refused as a reused id instead of forking.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_in_flight_in_another_workspace_is_never_forked_twice() {
    let (hook, forks) = counting_hook(Duration::from_millis(200));
    let (server, _repos) = spawn_admission_server(4, hook).await;
    let spawns: Vec<_> = (0..4)
        .map(|index| {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                server
                    .handle_spawn(
                        "cross-workspace",
                        &format!("admission-{index}"),
                        shell_options(),
                        None,
                    )
                    .await
            })
        })
        .collect();
    let (mut sessions, mut errors) = (Vec::new(), Vec::new());
    for spawn in spawns {
        match spawn.await.unwrap() {
            Ok(session_id) => sessions.push(session_id),
            Err(error) => errors.push(error.to_string()),
        }
    }
    close_all(&server, &sessions).await;
    assert_eq!(
        sessions.len(),
        1,
        "exactly one workspace gets the request: {errors:?}"
    );
    assert_eq!(errors.len(), 3);
    assert!(
        errors
            .iter()
            .all(|error| error.contains(SPAWN_REQUEST_REUSED)),
        "{errors:?}"
    );
    assert_eq!(forks.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(server.spawn_claims.in_flight(), 0);
}

// Different requests asking for one session id, in four workspaces at once: one owns it, the
// others wait for its claim and are then refused, and only one PTY is forked.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_requested_session_id_in_flight_is_owned_by_one_spawn() {
    let (hook, forks) = counting_hook(Duration::from_millis(200));
    let (server, _repos) = spawn_admission_server(4, hook).await;
    let requested = uuid::Uuid::new_v4().to_string();
    let spawns: Vec<_> = (0..8)
        .map(|index| {
            let server = Arc::clone(&server);
            let requested = requested.clone();
            tokio::spawn(async move {
                server
                    .handle_spawn_requested(
                        &format!("requested-{index}"),
                        &format!("admission-{}", index % 4),
                        shell_options(),
                        None,
                        Some(requested),
                    )
                    .await
            })
        })
        .collect();
    let (mut sessions, mut errors) = (Vec::new(), Vec::new());
    for spawn in spawns {
        match spawn.await.unwrap() {
            Ok(session_id) => sessions.push(session_id),
            Err(error) => errors.push(error),
        }
    }
    close_all(&server, &sessions).await;
    assert_eq!(sessions, vec![requested.clone()]);
    assert_eq!(errors.len(), 7);
    assert!(
            errors.iter().all(|error| matches!(
                error,
                SpawnError::Structured(error) if error.code == ferryx_foundation::ipc_error::IpcErrorCode::SessionIdConflict
            )),
            "{errors:?}"
        );
    assert_eq!(forks.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(server.spawn_claims.in_flight(), 0);
}

#[test]
fn spawn_claims_collide_on_request_requested_id_and_conversation() {
    let conversation =
        |agent: &str, id: &str, mode: Option<crate::daemon::protocol::ContinueMode>| {
            let provider_session = crate::daemon::protocol::AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::SessionId,
                id: id.into(),
                transcript_path: None,
            };
            match mode {
                None => TerminalStartup::AgentResume {
                    agent_type: agent.into(),
                    provider_session,
                    profile: None,
                },
                Some(mode) => TerminalStartup::AgentContinue {
                    agent_type: agent.into(),
                    provider_session,
                    mode,
                },
            }
        };
    let keys = |request: &str, requested: Option<&str>, startup: Option<TerminalStartup>| {
        SpawnClaimKeys::new(request, requested.map(str::to_string), startup.as_ref())
    };
    let plain = keys("r1", None, None);
    assert!(plain.collides(&keys("r1", None, None)));
    assert!(
        !plain.collides(&keys("r2", None, None)),
        "no requested id or conversation in common"
    );
    assert!(keys("r1", Some("s"), None).collides(&keys("r2", Some("s"), None)));
    assert!(!keys("r1", Some("s"), None).collides(&keys("r2", Some("t"), None)));
    let resume = keys("r1", None, Some(conversation("Claude", " c1 ", None)));
    // A resume and a continue of one conversation reserve the same conversation.
    assert!(resume.collides(&keys(
        "r2",
        None,
        Some(conversation(
            "claude",
            "c1",
            Some(crate::daemon::protocol::ContinueMode::Fork)
        ))
    )));
    assert!(!resume.collides(&keys("r2", None, Some(conversation("claude", "c2", None)))));
    assert!(!resume.collides(&keys("r2", None, Some(conversation("codex", "c1", None)))));
}

#[test]
fn session_meta_table_indexes_sessions_by_request() {
    let meta = |request: &str| StoredSessionMeta {
        created_at_unix_ms: None,
        lineage: None,
        spawned_agent: None,
        continuity_not_saved: false,
        machine_session: None,
        client_request_id: request.into(),
        workspace_id: "ws".into(),
        worktree: None,
        cwd: PathBuf::from("/repo"),
        provider_claim: None,
        spawn_fingerprint: SpawnRequestFingerprint {
            workspace_id: "ws".into(),
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
            provider_claim: None,
            startup: None,
            requested_session_id: None,
        },
        launch_profile: None,
        pane_name: None,
    };
    let mut table = SessionMetaTable::default();
    table.insert("a".into(), meta("r1"));
    table.insert("b".into(), meta("r1"));
    assert_eq!(
        table.sessions_for_request("r1").to_vec(),
        vec!["a".to_string(), "b".to_string()]
    );
    // Replacing a record moves it to its new request id.
    table.insert("a".into(), meta("r2"));
    assert_eq!(
        table.sessions_for_request("r1").to_vec(),
        vec!["b".to_string()]
    );
    assert_eq!(
        table.sessions_for_request("r2").to_vec(),
        vec!["a".to_string()]
    );
    table.remove("b");
    assert!(table.sessions_for_request("r1").is_empty());
    assert_eq!(table.len(), 1);
}
