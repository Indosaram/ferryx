//! Daemon client behaviour across a rolling handover: HANDOVER_BUSY is retried, a cached slot
//! whose peer went away is reconnected, streaming handshakes are bounded, a transient upgrade
//! failure stays retriable, and local-control classification is cached per session.
use super::*;
use tokio::net::UnixListener;

/// What the fake daemon does with one request frame.
enum Reply {
    Send(Box<DaemonResponse>),
    /// Close the connection without answering.
    Close,
    /// Keep the connection open and never answer.
    Silent,
}

type Handler = Arc<dyn Fn(usize, &DaemonRequest) -> Reply + Send + Sync>;

/// A scripted daemon on a private UDS socket. Every request frame (handshakes included) is
/// logged with the index of the connection it arrived on.
struct FakeDaemon {
    _root: tempfile::TempDir,
    socket: PathBuf,
    log: Arc<parking_lot::Mutex<Vec<(usize, DaemonRequest)>>>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeDaemon {
    fn start(handler: Handler) -> Self {
        let root = tempfile::Builder::new()
            .prefix("fxh")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = root.path().join("d.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let task_log = Arc::clone(&log);
        let task = tokio::spawn(async move {
            let mut index = 0usize;
            while let Ok((stream, _)) = listener.accept().await {
                let connection = index;
                index += 1;
                let handler = Arc::clone(&handler);
                let log = Arc::clone(&task_log);
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut reader = BufReader::new(read);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {}
                        }
                        let Ok(request) = serde_json::from_str::<DaemonRequest>(line.trim()) else {
                            return;
                        };
                        let reply = handler(connection, &request);
                        log.lock().push((connection, request));
                        match reply {
                            Reply::Send(response) => {
                                let mut json = serde_json::to_string(&*response).unwrap();
                                json.push('\n');
                                if write.write_all(json.as_bytes()).await.is_err() {
                                    return;
                                }
                            }
                            Reply::Close => return,
                            Reply::Silent => {
                                // Hold both halves open until the peer goes away.
                                let mut sink = String::new();
                                let _ = reader.read_line(&mut sink).await;
                                return;
                            }
                        }
                    }
                });
            }
        });
        Self {
            _root: root,
            socket,
            log,
            task,
        }
    }

    fn client(&self) -> DaemonClient {
        DaemonClient::new_with_socket(self.socket.clone())
    }

    fn count(&self, matches: impl Fn(&DaemonRequest) -> bool) -> usize {
        self.log.lock().iter().filter(|(_, r)| matches(r)).count()
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn handshake_ok() -> DaemonResponse {
    DaemonResponse::HandshakeOk {
        version: DAEMON_PROTOCOL_VERSION,
        pid: std::process::id(),
        epoch: 1,
        binary_path: None,
        binary_mtime_ms: None,
        daemon_version: None,
        capabilities: Vec::new(),
        admission_time_unix_ms: None,
    }
}

fn local_details() -> DaemonResponse {
    DaemonResponse::RemoteSessionDetailsOk {
        details: None,
        legacy_direct_ssh: false,
        paired: None,
    }
}

fn handover_busy() -> DaemonResponse {
    DaemonResponse::Error {
        code: Some(crate::daemon::handover::HANDOVER_BUSY.into()),
        message: "HANDOVER_BUSY: handover is committing".into(),
        details: None,
    }
}

fn is_write(request: &DaemonRequest) -> bool {
    matches!(request, DaemonRequest::Write { .. })
}

fn is_details(request: &DaemonRequest) -> bool {
    matches!(request, DaemonRequest::RemoteSessionDetails { .. })
}

#[tokio::test]
async fn handover_busy_write_is_retried_until_the_daemon_accepts_it() {
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler_writes = Arc::clone(&writes);
    let daemon = FakeDaemon::start(Arc::new(
        move |_: usize, request: &DaemonRequest| match request {
            DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
            DaemonRequest::RemoteSessionDetails { .. } => Reply::Send(Box::new(local_details())),
            DaemonRequest::Write { .. } => {
                if handler_writes.fetch_add(1, Ordering::SeqCst) == 0 {
                    Reply::Send(Box::new(handover_busy()))
                } else {
                    Reply::Send(Box::new(DaemonResponse::WriteOk))
                }
            }
            _ => Reply::Close,
        },
    ));
    let client = daemon.client();
    tokio::time::timeout(
        Duration::from_secs(5),
        client.write_terminal("busy-session", b"x".to_vec()),
    )
    .await
    .expect("write settles")
    .expect("a HANDOVER_BUSY refusal is retried, not reported");
    assert_eq!(daemon.count(is_write), 2);
}

#[tokio::test]
async fn persistent_handover_busy_keeps_its_code_and_reports_nothing_written() {
    let daemon = FakeDaemon::start(Arc::new(
        |_: usize, request: &DaemonRequest| match request {
            DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
            DaemonRequest::RemoteSessionDetails { .. } => Reply::Send(Box::new(local_details())),
            DaemonRequest::Write { .. } | DaemonRequest::Resize { .. } => {
                Reply::Send(Box::new(handover_busy()))
            }
            _ => Reply::Close,
        },
    ));
    let client = daemon.client();
    let error = tokio::time::timeout(
        super::HANDOVER_BUSY_RETRY_BUDGET + Duration::from_secs(5),
        client.write_terminal("busy-session", b"x".to_vec()),
    )
    .await
    .expect("write settles")
    .expect_err("a daemon that stays busy is reported");
    assert_eq!(error.code, IpcErrorCode::from_code_str("HANDOVER_BUSY"));
    let details = error.details.expect("details");
    assert_eq!(details["inputWritten"], false);
    assert_eq!(details["kind"], "busy");

    let error = tokio::time::timeout(
        super::HANDOVER_BUSY_RETRY_BUDGET + Duration::from_secs(5),
        client.resize_terminal("busy-session", 80, 24),
    )
    .await
    .expect("resize settles")
    .expect_err("a daemon that stays busy is reported");
    assert_eq!(error.code, IpcErrorCode::from_code_str("HANDOVER_BUSY"));
}

#[tokio::test]
async fn a_cached_slot_whose_peer_closed_is_reconnected_and_the_write_lands_once() {
    let daemon = FakeDaemon::start(Arc::new(
        |_: usize, request: &DaemonRequest| match request {
            DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
            DaemonRequest::RemoteSessionDetails { .. } => Reply::Send(Box::new(local_details())),
            DaemonRequest::Write { .. } => Reply::Send(Box::new(DaemonResponse::WriteOk)),
            _ => Reply::Close,
        },
    ));
    let client = daemon.client();
    client
        .require_local_control("handed-over")
        .await
        .expect("cache local classification before handover");
    // The slot holds a connection to a predecessor that committed and closed it.
    let (dead_client, dead_peer) = tokio::net::UnixStream::pair().unwrap();
    drop(dead_peer);
    let (reader, writer) = dead_client.into_split();
    client.local_connections.lock().insert(
        "handed-over".into(),
        Arc::new(LocalSessionSlot {
            connection: Mutex::new(Some(ActiveConnection {
                reader: BufReader::new(reader),
                writer,
                capabilities: Vec::new(),
            })),
            active_refs: std::sync::atomic::AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }),
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        client.write_terminal("handed-over", b"after-commit".to_vec()),
    )
    .await
    .expect("write settles")
    .expect("a dead cached slot is reconnected");
    assert_eq!(
        daemon.count(is_write),
        1,
        "the write is delivered exactly once"
    );
}

#[tokio::test]
async fn an_applied_write_without_a_reply_is_not_replayed() {
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let applied = Arc::clone(&writes);
    let daemon = FakeDaemon::start(Arc::new(
        move |_: usize, request: &DaemonRequest| match request {
            DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
            DaemonRequest::RemoteSessionDetails { .. } => Reply::Send(Box::new(local_details())),
            DaemonRequest::Write { .. } => {
                if applied.fetch_add(1, Ordering::SeqCst) == 0 {
                    Reply::Close
                } else {
                    Reply::Send(Box::new(DaemonResponse::WriteOk))
                }
            }
            _ => Reply::Close,
        },
    ));
    let client = daemon.client();
    client
        .require_local_control("lost-reply")
        .await
        .expect("warm cached slot");

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.write_terminal("lost-reply", b"run-once\n".to_vec()),
    )
    .await
    .expect("write settles");

    assert_eq!(
        writes.load(Ordering::SeqCst),
        1,
        "lost reply must not replay input"
    );
    let error = result.expect_err("delivery without acknowledgment is ambiguous");
    assert_eq!(
        error.details.expect("delivery details")["type"],
        "ambiguousDelivery"
    );
}

#[tokio::test]
async fn attach_to_a_peer_that_never_answers_the_handshake_fails_within_six_seconds() {
    let daemon = FakeDaemon::start(Arc::new(|_: usize, _: &DaemonRequest| Reply::Silent));
    let client = daemon.client();
    let outcome = tokio::time::timeout(Duration::from_secs(6), client.attach("s1", None)).await;
    let error = match outcome {
        Ok(Err(error)) => error,
        Ok(Ok(_)) => panic!("a silent peer cannot attach"),
        Err(_) => panic!("attach hung on a silent handshake"),
    };
    assert_ne!(error.code, IpcErrorCode::InternalError, "{error:?}");
}

#[tokio::test]
async fn subscriptions_to_a_peer_that_never_answers_fail_within_six_seconds() {
    let daemon = FakeDaemon::start(Arc::new(|_: usize, _: &DaemonRequest| Reply::Silent));
    let client = daemon.client();
    let events =
        tokio::time::timeout(Duration::from_secs(6), client.subscribe_remote_events()).await;
    assert!(
        matches!(events, Ok(Err(_))),
        "remote events hung or succeeded"
    );
    let dag = tokio::time::timeout(Duration::from_secs(6), client.subscribe_dag("ws", "/p")).await;
    assert!(
        matches!(dag, Ok(Err(_))),
        "dag subscription hung or succeeded"
    );
}

#[tokio::test]
async fn a_list_sessions_failure_leaves_the_upgrade_retriable() {
    let daemon = FakeDaemon::start(Arc::new(
        |_: usize, request: &DaemonRequest| match request {
            DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
            DaemonRequest::ListSessions => Reply::Send(Box::new(DaemonResponse::Error {
                code: None,
                message: "transient".into(),
                details: None,
            })),
            _ => Reply::Close,
        },
    ));
    let client = daemon.client();
    assert!(client.admit_upgrade_attempt());
    let control_dir = daemon.socket.parent().unwrap().to_path_buf();
    tokio::time::timeout(
        Duration::from_secs(5),
        DaemonClient::run_upgrade_attempt(
            client.upgrade_rpc_client(),
            client.clone(),
            control_dir,
            StaleDaemon {
                version: Some("2026.1.1".into()),
                ..StaleDaemon::default()
            },
            || async {
                Err::<crate::daemon::runtime_stage::StagedRuntime, String>("not staged".into())
            },
            UpgradeRetryPolicy {
                busy_retry_delays: &[],
                result_window: Duration::ZERO,
            },
        ),
    )
    .await
    .expect("upgrade attempt settles");
    assert!(
        !client.upgrade_requested.load(Ordering::SeqCst),
        "a transient failure must not latch the upgrade for the rest of the run"
    );
}

/// UPGRADE_REFUSED is the daemon's "not now" (an in-flight spawn holds the handover gate, a
/// handover is already prepared, the successor job is busy). Latching it would keep this GUI on a
/// stale daemon for the rest of its run, so the attempt is released for a later handshake; any
/// other refusal code stays latched.
#[tokio::test]
async fn an_upgrade_refused_for_now_stays_retriable() {
    use crate::daemon::control::{self, ControlFailure, ControlReply, HelloReply};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    for (code, retriable) in [
        (control::CODE_UPGRADE_REFUSED, true),
        (control::CODE_BAD_REQUEST, false),
    ] {
        let daemon = FakeDaemon::start(Arc::new(
            |_: usize, request: &DaemonRequest| match request {
                DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
                DaemonRequest::ListSessions => {
                    Reply::Send(Box::new(DaemonResponse::ListSessionsOk {
                        epoch: 1,
                        sessions: Vec::new(),
                    }))
                }
                _ => Reply::Close,
            },
        ));
        let control_dir = daemon.socket.parent().unwrap().to_path_buf();
        let listener = UnixListener::bind(control_dir.join(control::CONTROL_SOCKET_FILE)).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let reply = match control::decode_request(&line).unwrap() {
                    control::ControlRequest::Hello => ControlReply::Hello(HelloReply {
                        daemon_version: "2026.1.1".into(),
                        protocol_version: DAEMON_PROTOCOL_VERSION,
                        pid: 1,
                        start_time: 1,
                        generation_key: None,
                        epoch: 1,
                        ops: ["Hello", "RequestUpgrade", "handover-v1"]
                            .map(String::from)
                            .to_vec(),
                    }),
                    _ => ControlReply::Failed(ControlFailure::code(code)),
                };
                let frame = control::to_line(&control::encode_reply(&reply));
                write.write_all(frame.as_bytes()).await.unwrap();
            }
        });
        let client = daemon.client();
        assert!(client.admit_upgrade_attempt());
        tokio::time::timeout(
            Duration::from_secs(5),
            DaemonClient::run_upgrade_attempt(
                client.upgrade_rpc_client(),
                client.clone(),
                control_dir,
                StaleDaemon {
                    version: Some("2026.1.1".into()),
                    ..StaleDaemon::default()
                },
                || async {
                    Ok(crate::daemon::runtime_stage::StagedRuntime {
                        key: "gen-new".into(),
                        executable: PathBuf::from("/staged/gen-new/ferryx"),
                    })
                },
                UpgradeRetryPolicy {
                    busy_retry_delays: &[],
                    result_window: Duration::ZERO,
                },
            ),
        )
        .await
        .expect("upgrade attempt settles");
        assert_eq!(
            !client.upgrade_requested.load(Ordering::SeqCst),
            retriable,
            "{code}: retriable={retriable}"
        );
        server.abort();
    }
}

/// An accepted RequestUpgrade whose candidate recorded the predecessor's HANDOVER_BUSY commit
/// refusal is asked again (Air, 2026-12-13: 2026.1213.1 refused the commit and the GUI never
/// retried). Any other recorded code ends the attempt after one request. The control daemon here
/// records the outcome before it answers UpgradeAccepted, and answers Hello as the new generation
/// after a second request, so nothing waits on time.
static DEFERRED_BANNER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn a_commit_refused_handover_busy_is_requested_again() {
    let _banner_guard = DEFERRED_BANNER_LOCK.lock().await;
    use crate::daemon::control::{self, ControlReply, HelloReply};
    use crate::daemon::handover_request::{write_outcome, CandidateOutcome, OUTCOME_ABORTED};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    for (first_code, expected_requests) in [
        (crate::daemon::handover::HANDOVER_BUSY, 2),
        (OUTCOME_ABORTED, 1),
    ] {
        let daemon = FakeDaemon::start(Arc::new(
            |_: usize, request: &DaemonRequest| match request {
                DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
                DaemonRequest::ListSessions => {
                    Reply::Send(Box::new(DaemonResponse::ListSessionsOk {
                        epoch: 1,
                        sessions: Vec::new(),
                    }))
                }
                _ => Reply::Close,
            },
        ));
        let control_dir = daemon.socket.parent().unwrap().to_path_buf();
        let listener = UnixListener::bind(control_dir.join(control::CONTROL_SOCKET_FILE)).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let took_over = Arc::new(AtomicBool::new(false));
        let server = {
            let (requests, took_over, dir) = (
                Arc::clone(&requests),
                Arc::clone(&took_over),
                control_dir.clone(),
            );
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let (requests, took_over, dir) =
                        (Arc::clone(&requests), Arc::clone(&took_over), dir.clone());
                    tokio::spawn(async move {
                        let (read, mut write) = stream.into_split();
                        let mut lines = BufReader::new(read).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let reply = match control::decode_request(&line).unwrap() {
                                control::ControlRequest::Hello => ControlReply::Hello(HelloReply {
                                    daemon_version: "2026.1.1".into(),
                                    protocol_version: DAEMON_PROTOCOL_VERSION,
                                    pid: 1,
                                    start_time: 1,
                                    generation_key: took_over
                                        .load(Ordering::SeqCst)
                                        .then(|| "gen-new".to_string()),
                                    epoch: 1,
                                    ops: ["Hello", "RequestUpgrade", "handover-v1"]
                                        .map(String::from)
                                        .to_vec(),
                                }),
                                control::ControlRequest::RequestUpgrade { .. } => {
                                    if requests.fetch_add(1, Ordering::SeqCst) == 0 {
                                        write_outcome(
                                            &dir,
                                            &CandidateOutcome {
                                                generation_key: "gen-new".into(),
                                                code: first_code.into(),
                                                request_expires_at_unix_ms:
                                                    crate::daemon::owner_admission::unix_now_ms()
                                                        + 30_000,
                                            },
                                        )
                                        .unwrap();
                                    } else {
                                        took_over.store(true, Ordering::SeqCst);
                                    }
                                    ControlReply::UpgradeAccepted
                                }
                                _ => ControlReply::Failed(control::ControlFailure::code(
                                    control::CODE_BAD_REQUEST,
                                )),
                            };
                            let frame = control::to_line(&control::encode_reply(&reply));
                            write.write_all(frame.as_bytes()).await.unwrap();
                        }
                    });
                }
            })
        };
        let client = daemon.client();
        assert!(client.admit_upgrade_attempt());
        tokio::time::timeout(
            Duration::from_secs(10),
            DaemonClient::run_upgrade_attempt(
                client.upgrade_rpc_client(),
                client.clone(),
                control_dir,
                StaleDaemon {
                    version: Some("2026.1.1".into()),
                    ..StaleDaemon::default()
                },
                || async {
                    Ok(crate::daemon::runtime_stage::StagedRuntime {
                        key: "gen-new".into(),
                        executable: PathBuf::from("/staged/gen-new/ferryx"),
                    })
                },
                UpgradeRetryPolicy {
                    busy_retry_delays: &[Duration::ZERO; 3],
                    result_window: Duration::from_secs(5),
                },
            ),
        )
        .await
        .expect("upgrade attempt settles");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            expected_requests,
            "{first_code}"
        );
        assert_eq!(
            took_over.load(Ordering::SeqCst),
            expected_requests == 2,
            "{first_code}"
        );
        if first_code == crate::daemon::handover::HANDOVER_BUSY {
            assert_eq!(
                crate::daemon::client::deferred_upgrade_banner(),
                None,
                "deferred banner clears once the handover takes over"
            );
        }
        server.abort();
    }
}

/// When every retry is refused HANDOVER_BUSY, the process records a deferred-upgrade banner so
/// the desktop shell can tell the owner the update is waiting instead of staying silent.
#[tokio::test]
async fn deferred_upgrade_banner_stands_when_handover_busy_exhausts_retries() {
    let _banner_guard = DEFERRED_BANNER_LOCK.lock().await;
    use crate::daemon::control::{self, ControlReply, HelloReply};
    use crate::daemon::handover_request::{write_outcome, CandidateOutcome};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let daemon = FakeDaemon::start(Arc::new(
        |_: usize, request: &DaemonRequest| match request {
            DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
            _ => Reply::Close,
        },
    ));
    let control_dir = daemon.socket.parent().unwrap().to_path_buf();
    let listener = UnixListener::bind(control_dir.join(control::CONTROL_SOCKET_FILE)).unwrap();
    let server = {
        let dir = control_dir.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let dir = dir.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let reply = match control::decode_request(&line).unwrap() {
                            control::ControlRequest::Hello => ControlReply::Hello(HelloReply {
                                daemon_version: "2026.1.1".into(),
                                protocol_version: DAEMON_PROTOCOL_VERSION,
                                pid: 1,
                                start_time: 1,
                                generation_key: Some("gen-old".into()),
                                epoch: 1,
                                ops: ["Hello", "RequestUpgrade", "handover-v1"]
                                    .map(String::from)
                                    .to_vec(),
                            }),
                            control::ControlRequest::RequestUpgrade { .. } => {
                                write_outcome(
                                    &dir,
                                    &CandidateOutcome {
                                        generation_key: "gen-new".into(),
                                        code: crate::daemon::handover::HANDOVER_BUSY.into(),
                                        request_expires_at_unix_ms:
                                            crate::daemon::owner_admission::unix_now_ms() + 30_000,
                                    },
                                )
                                .unwrap();
                                ControlReply::UpgradeAccepted
                            }
                            _ => ControlReply::Failed(control::ControlFailure::code(
                                control::CODE_BAD_REQUEST,
                            )),
                        };
                        let frame = control::to_line(&control::encode_reply(&reply));
                        write.write_all(frame.as_bytes()).await.unwrap();
                    }
                });
            }
        })
    };
    let client = daemon.client();
    assert!(client.admit_upgrade_attempt());
    tokio::time::timeout(
        Duration::from_secs(10),
        DaemonClient::run_upgrade_attempt(
            client.upgrade_rpc_client(),
            client.clone(),
            control_dir,
            StaleDaemon {
                version: Some("2026.1.1".into()),
                ..StaleDaemon::default()
            },
            || async {
                Ok(crate::daemon::runtime_stage::StagedRuntime {
                    key: "gen-new".into(),
                    executable: PathBuf::from("/staged/gen-new/ferryx"),
                })
            },
            UpgradeRetryPolicy {
                busy_retry_delays: &[Duration::ZERO],
                result_window: Duration::from_secs(5),
            },
        ),
    )
    .await
    .expect("upgrade attempt settles");
    assert_eq!(
        crate::daemon::client::deferred_upgrade_banner().as_deref(),
        Some(crate::daemon::client::DEFERRED_UPGRADE_BUSY_BANNER)
    );
    server.abort();
}

#[tokio::test]
async fn a_second_local_write_on_the_same_session_sends_no_classification() {
    let daemon = FakeDaemon::start(Arc::new(
        |_: usize, request: &DaemonRequest| match request {
            DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
            DaemonRequest::RemoteSessionDetails { .. } => Reply::Send(Box::new(local_details())),
            DaemonRequest::Write { .. } => Reply::Send(Box::new(DaemonResponse::WriteOk)),
            _ => Reply::Close,
        },
    ));
    let client = daemon.client();
    for chunk in [b"a".to_vec(), b"b".to_vec()] {
        tokio::time::timeout(
            Duration::from_secs(5),
            client.write_terminal("local", chunk),
        )
        .await
        .expect("write settles")
        .expect("local write");
    }
    assert_eq!(daemon.count(is_write), 2);
    assert_eq!(
        daemon.count(is_details),
        1,
        "the local classification is cached"
    );
}

/// Single-daemon hosts (no retired `ferryx-ptykeeper` sidecar) preserve live PTYs via rolling
/// `SCM_RIGHTS` handover when `control-v1` advertises `RequestUpgrade` + `handover-v1`. Auto-upgrade
/// must NOT defer just because live sessions exist without a separate keeper.
#[tokio::test]
async fn single_daemon_with_live_sessions_and_no_keeper_still_auto_upgrades_via_control() {
    use crate::daemon::control::{self, ControlReply, HelloReply};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    let daemon = FakeDaemon::start(Arc::new(
        |_: usize, request: &DaemonRequest| match request {
            DaemonRequest::Handshake { .. } => Reply::Send(Box::new(handshake_ok())),
            DaemonRequest::ListSessions => Reply::Send(Box::new(DaemonResponse::Error {
                code: None,
                message: "list_sessions should not gate control-v1 handover".into(),
                details: None,
            })),
            _ => Reply::Close,
        },
    ));
    let control_dir = daemon.socket.parent().unwrap().to_path_buf();
    let listener = UnixListener::bind(control_dir.join(control::CONTROL_SOCKET_FILE)).unwrap();
    let saw_upgrade = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_upgrade_srv = Arc::clone(&saw_upgrade);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let saw = Arc::clone(&saw_upgrade_srv);
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let reply = match control::decode_request(&line).unwrap() {
                        control::ControlRequest::Hello => ControlReply::Hello(HelloReply {
                            daemon_version: "2026.1218.90".into(),
                            protocol_version: DAEMON_PROTOCOL_VERSION,
                            pid: 1,
                            start_time: 1,
                            generation_key: saw
                                .load(Ordering::SeqCst)
                                .then(|| "gen-single-daemon".to_string()),
                            epoch: 1,
                            ops: ["Hello", "RequestUpgrade", "handover-v1"]
                                .map(String::from)
                                .to_vec(),
                        }),
                        control::ControlRequest::RequestUpgrade { .. } => {
                            saw.store(true, Ordering::SeqCst);
                            ControlReply::UpgradeAccepted
                        }
                        _ => ControlReply::Failed(control::ControlFailure::code(
                            control::CODE_BAD_REQUEST,
                        )),
                    };
                    let frame = control::to_line(&control::encode_reply(&reply));
                    let _ = write.write_all(frame.as_bytes()).await;
                }
            });
        }
    });

    let client = daemon.client();
    assert!(client.admit_upgrade_attempt());
    tokio::time::timeout(
        Duration::from_secs(5),
        DaemonClient::run_upgrade_attempt(
            client.upgrade_rpc_client(),
            client.clone(),
            control_dir,
            StaleDaemon {
                version: Some("2026.1218.90".into()),
                ..StaleDaemon::default()
            },
            || async {
                Ok(crate::daemon::runtime_stage::StagedRuntime {
                    key: "gen-single-daemon".into(),
                    executable: PathBuf::from("/staged/gen-single-daemon/ferryx"),
                })
            },
            UpgradeRetryPolicy {
                busy_retry_delays: &[],
                result_window: Duration::from_secs(2),
            },
        ),
    )
    .await
    .expect("upgrade attempt settles");
    assert!(
        saw_upgrade.load(Ordering::SeqCst),
        "single-daemon host advertising RequestUpgrade + handover-v1 must proceed to RequestUpgrade without a keeper"
    );
    server.abort();
}
