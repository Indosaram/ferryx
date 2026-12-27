use ferryx_daemon::daemon::protocol::{DaemonResponse, DaemonRequest, DAEMON_PROTOCOL_VERSION, HANDSHAKE_FULL_CAPABILITIES_V1, LocalSplitEnvelope, PreparedLocalSplit, SplitDelivery, SplitIdentity, SplitOperationResult, LOCAL_SPLIT_LIFECYCLE_CAPABILITY};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde_json::json;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;
use ferryx_daemon::daemon::client::*;

#[cfg(unix)]
fn stream_pair() -> (DaemonStream, DaemonStream) {
    tokio::net::UnixStream::pair().unwrap()
}

#[cfg(not(unix))]
async fn stream_pair() -> (DaemonStream, DaemonStream) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap());
    let (client, accepted) = tokio::join!(client, listener.accept());
    (client.unwrap(), accepted.unwrap().0)
}

use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncReadExt, AsyncWrite};

struct HeldWriter {
    inner: tokio::io::DuplexStream,
    stage: &'static str,
    entered: Option<tokio::sync::oneshot::Sender<()>>,
}

impl AsyncWrite for HeldWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.stage == "write" {
            if let Some(entered) = self.entered.take() {
                entered.send(()).unwrap();
            }
            return Poll::Pending;
        }
        Pin::new(&mut self.inner).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.stage == "flush" {
            if let Some(entered) = self.entered.take() {
                entered.send(()).unwrap();
            }
            return Poll::Pending;
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct HeldReader {
    entered: Option<tokio::sync::oneshot::Sender<()>>,
}

impl tokio::io::AsyncRead for HeldReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }
}

impl AsyncBufRead for HeldReader {
    fn poll_fill_buf(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<&[u8]>> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).unwrap();
        }
        Poll::Pending
    }
    fn consume(self: Pin<&mut Self>, _amount: usize) {}
}

fn identity() -> SplitIdentity {
    SplitIdentity {
        request_id: "98df3cfa-9ea5-4220-b2b6-365f70695e4f".into(),
        origin_epoch: "7".into(),
        expires_at_unix_ms: 601_000,
    }
}

fn prepared() -> PreparedLocalSplit {
    PreparedLocalSplit {
        identity: identity(),
        workspace_id: "fixture".into(),
        worktree: None,
        cwd: "/fixture".into(),
        shell: None,
        cols: 80,
        rows: 24,
    }
}

#[tokio::test(start_paused = true)]
async fn local_split_reliability_wire_deadline_transport() {
    for stage in ["write", "flush", "read", "handshakeRead", "connect"] {
        let (stream, mut peer) = tokio::io::duplex(4096);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let mut tasks = tokio::task::JoinSet::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(9);
        tasks.spawn(async move {
            let identity = identity();
            if stage == "connect" {
                return split_until(
                    deadline,
                    Some(&identity),
                    "connect",
                    SplitDelivery::NotSent,
                    async move {
                        let _owned_socket = stream;
                        entered_tx.send(()).unwrap();
                        std::future::pending::<Result<DaemonResponse, IpcError>>().await
                    },
                )
                .await;
            }
            let mut writer = HeldWriter {
                inner: stream,
                stage,
                entered: Some(entered_tx),
            };
            let mut reader = HeldReader {
                entered: if stage == "read" || stage == "handshakeRead" {
                    writer.entered.take()
                } else {
                    None
                },
            };
            split_exchange_until(
                &mut reader,
                &mut writer,
                &DaemonRequest::SpawnOperationStatus {
                    client_request_id: identity.request_id.clone(),
                    origin_epoch: 7,
                    expires_at_unix_ms: identity.expires_at_unix_ms,
                },
                Some(&identity),
                deadline,
                stage == "handshakeRead",
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        tokio::time::advance(Duration::from_secs(9)).await;
        let error = tasks.join_next().await.unwrap().unwrap().unwrap_err();
        assert_eq!(error.code, IpcErrorCode::SpawnAttemptTimeout);
        let details = error.details.unwrap();
        assert_eq!(details["stage"], stage);
        assert_eq!(
            details["delivery"],
            if stage == "connect" || stage == "handshakeRead" {
                "notSent"
            } else {
                "ambiguous"
            }
        );
        let mut discarded = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), peer.read_to_end(&mut discarded))
            .await
            .unwrap()
            .unwrap();
        assert!(tasks.is_empty());
        eprintln!(
            "LOCAL_SPLIT_TRANSPORT stage={stage} socket_disposed=true workers_joined=true"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn local_split_reliability_expired_before_write_is_not_sent() {
    let (mut writer, mut peer) = tokio::io::duplex(64);
    let (reader, _keepalive) = tokio::io::duplex(64);
    let mut reader = BufReader::new(reader);
    let error = split_exchange_until(
        &mut reader,
        &mut writer,
        &DaemonRequest::Ping,
        Some(&identity()),
        tokio::time::Instant::now(),
        false,
    )
    .await
    .unwrap_err();
    assert_eq!(error.details.unwrap()["delivery"], "notSent");
    drop(writer);
    assert_eq!(
        peer.read_u8().await.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}

struct Fixture {
    root: tempfile::TempDir,
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
    #[cfg(not(unix))]
    listener: tokio::net::TcpListener,
    client: DaemonClient,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("transport");
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        #[cfg(not(unix))]
        let listener = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            fs::write(&path, listener.local_addr().unwrap().port().to_string()).unwrap();
            // The daemon publishes daemon.token beside its port; a client bound to this
            // endpoint presents the token found beside it (read_transport_token_for).
            fs::write(
                path.with_file_name("daemon.token"),
                "fixture-transport-token",
            )
            .unwrap();
            listener
        };
        Self {
            root,
            listener,
            client: DaemonClient::new_with_socket(path),
        }
    }

    async fn accept(&self, capable: bool) -> ActiveConnection {
        let (stream, _) = self.listener.accept().await.unwrap();
        let (reader, writer) = stream.into_split();
        let mut connection = ActiveConnection {
            capabilities: Vec::new(),
            reader: BufReader::new(reader),
            writer,
        };
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                ..
            }
        ));
        reply(
            &mut connection,
            json!({"type":"handshakeOk", "version":DAEMON_PROTOCOL_VERSION,
            "pid":1, "epoch":7, "capabilities": if capable { vec![LOCAL_SPLIT_LIFECYCLE_CAPABILITY] } else { vec![] },
            "admissionTimeUnixMs":1000}),
        )
        .await;
        connection
    }
}

async fn read_request(connection: &mut ActiveConnection) -> DaemonRequest {
    let mut line = String::new();
    assert!(connection.reader.read_line(&mut line).await.unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}

async fn reply(connection: &mut ActiveConnection, value: serde_json::Value) {
    connection
        .writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

async fn eof(connection: &mut ActiveConnection) {
    let mut line = String::new();
    assert_eq!(connection.reader.read_line(&mut line).await.unwrap(), 0);
}

#[tokio::test]
async fn local_split_reliability_isolated_lifecycle_bypasses_general_slot() {
    let fixture = Fixture::new().await;
    let general = fixture.client.connection.lock().await;
    let interactive = fixture.client.interactive_connection.lock().await;
    let action = async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(9);
        assert_eq!(
            fixture
                .client
                .prepare_local_split_until(&identity().request_id, deadline)
                .await
                .unwrap(),
            identity()
        );
        let error = fixture
            .client
            .create_local_split_until(&prepared(), deadline)
            .await
            .unwrap_err();
        assert_eq!(error.code, IpcErrorCode::SpawnRequestConflict);
        assert_eq!(error.details.unwrap()["delivery"], "confirmed");
        assert!(matches!(
            fixture
                .client
                .local_split_status_until(&identity(), deadline)
                .await
                .unwrap(),
            SplitOperationResult::Pending {
                cancel_requested: false
            }
        ));
        assert!(matches!(
            fixture
                .client
                .cancel_local_split_until(&identity(), deadline)
                .await
                .unwrap(),
            SplitOperationResult::Pending {
                cancel_requested: true
            }
        ));
    };
    let peer = async {
        let mut connection = fixture.accept(true).await;
        eof(&mut connection).await;
        // Create reconciles with the daemon before it writes: the create stage's first
        // request is a status probe, and only an `absent`/`canCreate` answer lets the
        // Spawn follow on the next dedicated connection.
        let mut connection = fixture.accept(true).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::SpawnOperationStatus { .. }
        ));
        reply(
            &mut connection,
            json!({"type":"spawnOperationOk", "operation":{"state":"absent", "canCreate":true}}),
        )
        .await;
        eof(&mut connection).await;
        let mut connection = fixture.accept(true).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::Spawn {
                local_split: Some(LocalSplitEnvelope {
                    origin_epoch: 7,
                    remaining_ms: 1..=9000,
                    ..
                }),
                ..
            }
        ));
        reply(
            &mut connection,
            json!({"type":"error", "message":"conflict", "code":"SPAWN_REQUEST_CONFLICT"}),
        )
        .await;
        eof(&mut connection).await;
        let mut connection = fixture.accept(true).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::SpawnOperationStatus { .. }
        ));
        reply(
            &mut connection,
            json!({"type":"spawnOperationOk", "operation":{"state":"pending", "cancelRequested":false}}),
        )
        .await;
        eof(&mut connection).await;
        let mut connection = fixture.accept(true).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::CancelSpawnOperation { .. }
        ));
        reply(
            &mut connection,
            json!({"type":"spawnOperationOk", "operation":{"state":"pending", "cancelRequested":true}}),
        )
        .await;
        eof(&mut connection).await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(action, peer);
    })
    .await
    .unwrap();
    assert!(!fixture.client.upgrade_requested.load(Ordering::SeqCst));
    drop((general, interactive));
    drop(fixture.listener);
    fixture.root.close().unwrap();
    eprintln!("LOCAL_SPLIT_TRANSPORT isolated=true sockets_disposed=5 cleanup=true");
}

#[tokio::test]
async fn local_split_reliability_unsupported_sends_no_create() {
    let fixture = Fixture::new().await;
    let action = async {
        let error = fixture
            .client
            .create_local_split_until(
                &prepared(),
                tokio::time::Instant::now() + Duration::from_secs(9),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, IpcErrorCode::UnsupportedCapability);
        assert_eq!(error.details.unwrap()["delivery"], "notSent");
    };
    let peer = async {
        let mut connection = fixture.accept(false).await;
        eof(&mut connection).await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(action, peer);
    })
    .await
    .unwrap();
    assert!(!fixture.client.upgrade_requested.load(Ordering::SeqCst));
    drop(fixture.listener);
    fixture.root.close().unwrap();
}

#[tokio::test]
async fn local_split_reliability_attach_deadline_disposes_private_socket() {
    for handshake_stall in [true, false] {
        let fixture = Fixture::new().await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let client = fixture.client.clone();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            client
                .attach_until(
                    "owned-backend",
                    None,
                    tokio::time::Instant::now() + Duration::from_secs(4),
                    false,
                )
                .await
        });
        let peer = async {
            let mut connection = if handshake_stall {
                let (stream, _) = fixture.listener.accept().await.unwrap();
                let (reader, writer) = stream.into_split();
                let mut connection = ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader),
                    writer,
                };
                assert!(matches!(
                    read_request(&mut connection).await,
                    DaemonRequest::Handshake { .. }
                ));
                connection
            } else {
                let mut connection = fixture.accept(true).await;
                assert!(matches!(
                    read_request(&mut connection).await,
                    DaemonRequest::Attach {
                        session_id,
                        after_sequence: None,
                        ..
                    } if session_id == "owned-backend"
                ));
                connection
            };
            entered_tx.send(()).unwrap();
            eof(&mut connection).await;
        };
        let check = async {
            entered_rx.await.unwrap();
            tokio::time::pause();
            struct ResumeClock;
            impl Drop for ResumeClock {
                fn drop(&mut self) {
                    tokio::time::resume();
                }
            }
            let clock = ResumeClock;
            tokio::time::advance(Duration::from_secs(4)).await;
            let result = tasks.join_next().await.unwrap().unwrap();
            drop(clock);
            let error = match result {
                Err(error) => error,
                Ok(attachment) => {
                    attachment.stream_task.abort();
                    panic!("stalled attach unexpectedly succeeded");
                }
            };
            let details = error.details.unwrap();
            assert_eq!(error.code, IpcErrorCode::SpawnAttemptTimeout);
            assert_eq!(
                details["stage"],
                if handshake_stall {
                    "handshakeRead"
                } else {
                    "read"
                }
            );
            assert_eq!(
                details["delivery"],
                if handshake_stall {
                    "notSent"
                } else {
                    "ambiguous"
                }
            );
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(peer, check);
        })
        .await
        .unwrap();
        assert!(!fixture.client.upgrade_requested.load(Ordering::SeqCst));
        assert!(tasks.is_empty());
        drop(fixture.listener);
        fixture.root.close().unwrap();
        eprintln!(
            "LOCAL_SPLIT_TRANSPORT attach_stall=true socket_disposed=true no_close=true cleanup=true"
        );
    }
}

#[tokio::test]
async fn local_split_reliability_attach_stream_outlives_deadline_and_disposes_on_drop() {
    let fixture = Fixture::new().await;
    let (attached_tx, attached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let action = async {
        let attachment = fixture
            .client
            .attach_until(
                "owned-backend",
                Some(17),
                tokio::time::Instant::now() + Duration::from_secs(4),
                false,
            )
            .await
            .unwrap();
        assert_eq!(attachment.session_id, "owned-backend");
        assert_eq!(attachment.epoch, 7);
        attached_tx.send(()).unwrap();
        release_rx.await.unwrap();
        assert!(!attachment.stream_task.is_finished());
        drop(attachment.messages);
        attachment.stream_task.await.unwrap();
    };
    let peer = async {
        let mut connection = fixture.accept(true).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::Attach {
                after_sequence: Some(17),
                ..
            }
        ));
        reply(
            &mut connection,
            json!({"type":"attachOk", "epoch":7, "sessionId":"owned-backend",
            "startSequence":17, "endSequence":17, "gap":null, "history":"", "historySegments":[],
            "ptyCols":80, "ptyRows":24, "remoteGeneration":null}),
        )
        .await;
        attached_rx.await.unwrap();
        tokio::time::pause();
        struct ResumeClock;
        impl Drop for ResumeClock {
            fn drop(&mut self) {
                tokio::time::resume();
            }
        }
        let clock = ResumeClock;
        tokio::time::advance(Duration::from_secs(10)).await;
        let mut byte = [0_u8; 1];
        std::future::poll_fn(|cx| {
            let mut buffer = tokio::io::ReadBuf::new(&mut byte);
            match tokio::io::AsyncRead::poll_read(
                Pin::new(&mut connection.reader),
                cx,
                &mut buffer,
            ) {
                Poll::Pending => Poll::Ready(()),
                Poll::Ready(result) => panic!(
                    "attachment lost its write half or sent unexpected control: {result:?}"
                ),
            }
        })
        .await;
        drop(clock);
        release_tx.send(()).unwrap();
        eof(&mut connection).await;
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(action, peer);
    })
    .await
    .unwrap();
    assert!(!fixture.client.upgrade_requested.load(Ordering::SeqCst));
    drop(fixture.listener);
    fixture.root.close().unwrap();
    eprintln!(
        "LOCAL_SPLIT_TRANSPORT attach_stream_retained=true receiver_drop_disposes=true cleanup=true"
    );
}

#[tokio::test]
async fn local_split_reliability_lost_create_reply_is_ambiguous_without_retry() {
    let fixture = Fixture::new().await;
    let action = async {
        let error = fixture
            .client
            .create_local_split_until(
                &prepared(),
                tokio::time::Instant::now() + Duration::from_secs(9),
            )
            .await
            .unwrap_err();
        assert_eq!(error.details.unwrap()["delivery"], "ambiguous");
        assert!(matches!(
            fixture
                .client
                .local_split_status_until(
                    &identity(),
                    tokio::time::Instant::now() + Duration::from_secs(9)
                )
                .await
                .unwrap(),
            SplitOperationResult::Pending { .. }
        ));
    };
    let peer = async {
        // The create stage reconciles first: one status probe, then exactly one Spawn write.
        let mut connection = fixture.accept(true).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::SpawnOperationStatus { .. }
        ));
        reply(
            &mut connection,
            json!({"type":"spawnOperationOk", "operation":{"state":"absent", "canCreate":true}}),
        )
        .await;
        eof(&mut connection).await;
        let mut connection = fixture.accept(true).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::Spawn { .. }
        ));
        drop(connection);
        let mut connection = fixture.accept(true).await;
        assert!(
            matches!(
                read_request(&mut connection).await,
                DaemonRequest::SpawnOperationStatus { .. }
            ),
            "Create was retransmitted"
        );
        reply(
            &mut connection,
            json!({"type":"spawnOperationOk", "operation":{"state":"pending", "cancelRequested":false}}),
        )
        .await;
        eof(&mut connection).await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(action, peer);
    })
    .await
    .unwrap();
    drop(fixture.listener);
    fixture.root.close().unwrap();
}

#[tokio::test]
async fn test_attach_stream_terminates_when_receiver_dropped() {
    let fixture = Fixture::new().await;
    let (attached_tx, attached_rx) = tokio::sync::oneshot::channel();
    let action = async {
        let attachment = fixture
            .client
            .attach("session-cancel-test", Some(10))
            .await
            .unwrap();
        assert_eq!(attachment.session_id, "session-cancel-test");
        assert_eq!(attachment.epoch, 7);
        assert!(!attachment.stream_task.is_finished());
        attached_tx.send(()).unwrap();
        // Dropping the receiver channel must cause the stream task to exit promptly,
        // even when the server sends no data and keeps the connection open.
        drop(attachment.messages);
        tokio::time::timeout(Duration::from_secs(2), attachment.stream_task)
            .await
            .expect("stream_task must terminate upon receiver drop without waiting for socket input")
            .unwrap();
    };
    let peer = async {
        let mut connection = fixture.accept(false).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::Attach {
                ref session_id,
                after_sequence: Some(10),
                ..
            } if session_id == "session-cancel-test"
        ));
        reply(
            &mut connection,
            json!({
                "type": "attachOk",
                "epoch": 7,
                "sessionId": "session-cancel-test",
                "startSequence": 10,
                "endSequence": 10,
                "gap": null,
                "history": "",
                "historySegments": [],
                "ptyCols": 80,
                "ptyRows": 24,
                "remoteGeneration": null,
            }),
        )
        .await;
        attached_rx.await.unwrap();
        // Peer keeps connection open without sending bytes.
        // When stream_task terminates, its write_half is dropped, so the peer sees EOF on read.
        eof(&mut connection).await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(action, peer);
    })
    .await
    .unwrap();
    drop(fixture.listener);
    fixture.root.close().unwrap();
}

#[tokio::test]
async fn test_describe_session_preserves_structured_error_code_and_details() {
    let fixture = Fixture::new().await;
    let action = async {
        // 1. describe_session preserves SESSION_NOT_FOUND code and details
        let err = fixture
            .client
            .describe_session("missing-session")
            .await
            .unwrap_err();
        assert_eq!(err.code, IpcErrorCode::SessionNotFound);
        assert_eq!(
            err.details.as_ref().unwrap()["sessionId"],
            "missing-session"
        );

        // 2. describe_session_identity preserves SESSION_NOT_FOUND code and details
        let err_ident = fixture
            .client
            .describe_session_identity("missing-session")
            .await
            .unwrap_err();
        assert_eq!(err_ident.code, IpcErrorCode::SessionNotFound);
        assert_eq!(
            err_ident.details.as_ref().unwrap()["sessionId"],
            "missing-session"
        );
    };
    let peer = async {
        let mut connection = fixture.accept(false).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::DescribeSession { ref session_id } if session_id == "missing-session"
        ));
        reply(
            &mut connection,
            json!({
                "type": "error",
                "message": "Session 'missing-session' not found",
                "code": "SESSION_NOT_FOUND",
                "details": {
                    "source": "daemon_describe",
                    "kind": "session_not_found",
                    "sessionId": "missing-session",
                }
            }),
        )
        .await;

        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::DescribeSession { ref session_id } if session_id == "missing-session"
        ));
        reply(
            &mut connection,
            json!({
                "type": "error",
                "message": "Session 'missing-session' not found",
                "code": "SESSION_NOT_FOUND",
                "details": {
                    "source": "daemon_describe",
                    "kind": "session_not_found",
                    "sessionId": "missing-session",
                }
            }),
        )
        .await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(action, peer);
    })
    .await
    .unwrap();
    drop(fixture.listener);
    fixture.root.close().unwrap();
}

#[tokio::test]
async fn test_upgrade_invalidation_clears_local_and_interactive_cached_connections() {
    let fixture = Fixture::new().await;
    let session_id = "test-upgrade-inval-session";

    #[cfg(unix)]
    let (client_stream, server_stream) = stream_pair();
    #[cfg(not(unix))]
    let (client_stream, server_stream) = stream_pair().await;

    let (reader, writer) = client_stream.into_split();
    fixture.client.local_connections.lock().insert(
        session_id.into(),
        Arc::new(LocalSessionSlot {
            connection: Mutex::new(Some(ActiveConnection {
                capabilities: Vec::new(),
                reader: BufReader::new(reader),
                writer,
            })),
            active_refs: std::sync::atomic::AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }),
    );

    let remote_slot = Arc::new(RemoteSessionSlot {
        connection: Mutex::new(None),
        permits: parking_lot::Mutex::new(ClientQueuePermits {
            allocated_entries: 0,
            allocated_bytes: 0,
        }),
        active_refs: std::sync::atomic::AtomicUsize::new(0),
        closed: AtomicBool::new(false),
    });
    fixture
        .client
        .remote_connections
        .lock()
        .insert(session_id.into(), remote_slot);

    #[cfg(unix)]
    let (spawn_client_stream, spawn_server_stream) = stream_pair();
    #[cfg(not(unix))]
    let (spawn_client_stream, spawn_server_stream) = stream_pair().await;

    let (spawn_reader, spawn_writer) = spawn_client_stream.into_split();
    let spawn_gen = fixture.client.spawn_connections.current_generation();
    fixture.client.spawn_connections.put_idle(
        ActiveConnection {
            capabilities: Vec::new(),
            reader: BufReader::new(spawn_reader),
            writer: spawn_writer,
        },
        spawn_gen,
    );

    assert!(!fixture.client.local_connections.lock().is_empty());
    assert!(!fixture.client.remote_connections.lock().is_empty());
    assert_eq!(fixture.client.spawn_connections.idle_len(), 1);

    fixture.client.invalidate_cached_connections().await;

    assert!(fixture.client.local_connections.lock().is_empty());
    assert!(fixture.client.remote_connections.lock().is_empty());
    assert!(fixture.client.connection.lock().await.is_none());
    assert!(fixture.client.interactive_connection.lock().await.is_none());
    assert_eq!(fixture.client.spawn_connections.idle_len(), 0);

    drop(spawn_server_stream);
    drop(server_stream);
    drop(fixture.listener);
    fixture.root.close().unwrap();
}

#[tokio::test]
async fn spawn_connection_pool_runs_concurrent_spawns_in_parallel_and_reuses_idle_slots() {
    let fixture = Fixture::new().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));

    let peer = async {
        let mut handlers = Vec::new();
        for _ in 0..2 {
            let (stream, _) = fixture.listener.accept().await.unwrap();
            let barrier = Arc::clone(&barrier);
            handlers.push(tokio::spawn(async move {
                let (reader, writer) = stream.into_split();
                let mut conn = ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader),
                    writer,
                };
                assert!(matches!(
                    read_request(&mut conn).await,
                    DaemonRequest::Handshake {
                        version: DAEMON_PROTOCOL_VERSION,
                        ..
                    }
                ));
                reply(
                    &mut conn,
                    json!({
                        "type": "handshakeOk",
                        "version": DAEMON_PROTOCOL_VERSION,
                        "pid": 1,
                        "epoch": 7,
                        "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
                        "admissionTimeUnixMs": 1000
                    }),
                )
                .await;

                let mut first_spawn = true;
                let mut line = String::new();
                loop {
                    line.clear();
                    let read = conn.reader.read_line(&mut line).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                    let client_request_id = match req {
                        DaemonRequest::Spawn {
                            client_request_id, ..
                        } => client_request_id,
                        other => panic!("unexpected spawn pool request: {other:?}"),
                    };
                    if first_spawn {
                        first_spawn = false;
                        // Both concurrent spawns must reach the server simultaneously;
                        // serializing on a single connection deadlocks here.
                        barrier.wait().await;
                    }
                    let session_id = format!("session-{client_request_id}");
                    reply(
                        &mut conn,
                        json!({
                            "type": "spawnOk",
                            "sessionId": session_id,
                            "epoch": 7,
                            "session": {
                                "sessionId": session_id,
                                "workspaceId": "ws-pool",
                                "worktree": null,
                                "cwd": null,
                                "cols": 80,
                                "rows": 24,
                                "running": true,
                                "startSequence": null,
                                "endSequence": null
                            }
                        }),
                    )
                    .await;
                }
            }));
        }
        for handler in handlers {
            handler.await.unwrap();
        }
    };

    let spawn_opts = || ferryx_daemon::daemon::session_service::SpawnOptions {
        worktree: None,
        cwd: None,
        cols: 80,
        rows: 24,
        shell: None,
    };

    let action = async {
        let (first, second) = tokio::join!(
            fixture.client.spawn_terminal_with_startup(
                "req-1".into(),
                "ws-pool".into(),
                spawn_opts(),
                None,
                None,
            ),
            fixture.client.spawn_terminal_with_startup(
                "req-2".into(),
                "ws-pool".into(),
                spawn_opts(),
                None,
                None,
            ),
        );
        assert_eq!(first.unwrap().session_id, "session-req-1");
        assert_eq!(second.unwrap().session_id, "session-req-2");
        assert_eq!(fixture.client.spawn_connections.idle_len(), 2);

        // A third spawn reuses one of the two cached idle connections (no 3rd accept).
        let third = fixture
            .client
            .spawn_terminal_with_startup(
                "req-3".into(),
                "ws-pool".into(),
                spawn_opts(),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(third.session_id, "session-req-3");
        assert_eq!(fixture.client.spawn_connections.idle_len(), 2);

        // Invalidation closes every pooled connection so server tasks observe EOF.
        fixture.client.invalidate_cached_connections().await;
        assert_eq!(fixture.client.spawn_connections.idle_len(), 0);
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(peer, action);
    })
    .await
    .unwrap();

    drop(fixture.listener);
    fixture.root.close().unwrap();
}

/// A paste probes `supports_paste_cancel` before its first byte, and the keys typed after it
/// wait for the paste. The probe must answer from the epoch's handshake capabilities while an
/// unrelated request still holds the shared general connection.
#[tokio::test]
async fn paste_capability_probe_does_not_wait_for_a_busy_general_connection() {
    let fixture = Fixture::new().await;
    let (request_seen_tx, request_seen) = tokio::sync::oneshot::channel();
    let (release_tx, release) = tokio::sync::oneshot::channel::<()>();

    let peer = async {
        let (stream, _) = fixture.listener.accept().await.unwrap();
        let (reader, writer) = stream.into_split();
        let mut conn = ActiveConnection {
            capabilities: Vec::new(),
            reader: BufReader::new(reader),
            writer,
        };
        assert!(matches!(
            read_request(&mut conn).await,
            DaemonRequest::Handshake { .. }
        ));
        reply(
            &mut conn,
            json!({
                "type": "handshakeOk",
                "version": DAEMON_PROTOCOL_VERSION,
                "pid": 1,
                "epoch": 7,
                "capabilities": [
                    HANDSHAKE_FULL_CAPABILITIES_V1,
                    ferryx_daemon::daemon::protocol::PASTE_CANCEL_CAPABILITY
                ],
                "admissionTimeUnixMs": 1000
            }),
        )
        .await;
        // The general request arrives and is left unanswered until the probe has returned.
        assert!(matches!(
            read_request(&mut conn).await,
            DaemonRequest::ListSessions
        ));
        request_seen_tx.send(()).unwrap();
        release.await.unwrap();
        reply(
            &mut conn,
            json!({ "type": "listSessionsOk", "epoch": 7, "sessions": [] }),
        )
        .await;
    };

    let busy = fixture.client.list_sessions();
    let probe = async {
        request_seen.await.unwrap();
        let supported = tokio::time::timeout(
            Duration::from_secs(5),
            fixture.client.supports_paste_cancel(),
        )
        .await
        .expect("the probe answered while the general connection was busy");
        release_tx.send(()).unwrap();
        supported
    };

    let (_, sessions, supported) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(peer, busy, probe)
    })
    .await
    .unwrap();
    assert!(sessions.unwrap().is_empty());
    assert!(supported);
    drop(fixture.listener);
    fixture.root.close().unwrap();
}

#[tokio::test]
async fn supports_capability_uses_handshake_cache_and_falls_back_once_for_legacy_daemons() {
    // 1. Modern daemon advertising HANDSHAKE_FULL_CAPABILITIES_V1: 0 GetCapabilities RPCs.
    {
        let fixture = Fixture::new().await;
        let get_caps_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peer_calls = Arc::clone(&get_caps_calls);

        let peer = async {
            let (stream, _) = fixture.listener.accept().await.unwrap();
            let (reader, writer) = stream.into_split();
            let mut conn = ActiveConnection {
                capabilities: Vec::new(),
                reader: BufReader::new(reader),
                writer,
            };
            assert!(matches!(
                read_request(&mut conn).await,
                DaemonRequest::Handshake {
                    version: DAEMON_PROTOCOL_VERSION,
                    ..
                }
            ));
            reply(
                &mut conn,
                json!({
                    "type": "handshakeOk",
                    "version": DAEMON_PROTOCOL_VERSION,
                    "pid": 1,
                    "epoch": 7,
                    "capabilities": [
                        HANDSHAKE_FULL_CAPABILITIES_V1,
                        ferryx_daemon::daemon::protocol::AGENT_LAUNCH_CAPABILITY,
                        ferryx_daemon::daemon::protocol::CONTROL_STREAM_CAPABILITY
                    ],
                    "admissionTimeUnixMs": 1000
                }),
            )
            .await;
            let mut line = String::new();
            if conn.reader.read_line(&mut line).await.unwrap() > 0 {
                let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                if matches!(req, DaemonRequest::GetCapabilities) {
                    peer_calls.fetch_add(1, Ordering::SeqCst);
                }
                panic!("modern daemon should receive zero requests, got: {req:?}");
            }
        };

        let action = async {
            assert!(fixture.client.supports_agent_launch().await);
            assert!(fixture.client.supports_control_stream().await);
            assert!(!fixture.client.supports_paste_cancel().await);
            assert!(!fixture.client.supports_setup_command().await);
            assert!(!fixture.client.supports_terminal_continue().await);
            // Repeat calls still hit cache with zero RPCs.
            assert!(fixture.client.supports_agent_launch().await);
            assert!(!fixture.client.supports_paste_cancel().await);
            fixture.client.invalidate_cached_connections().await;
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(peer, action);
        })
        .await
        .unwrap();
        assert_eq!(get_caps_calls.load(Ordering::SeqCst), 0);
        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    // 2. Legacy daemon without HANDSHAKE_FULL_CAPABILITIES_V1: at most 1 GetCapabilities RPC.
    {
        let fixture = Fixture::new().await;
        let get_caps_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peer_calls = Arc::clone(&get_caps_calls);

        let peer = async {
            let (stream, _) = fixture.listener.accept().await.unwrap();
            let (reader, writer) = stream.into_split();
            let mut conn = ActiveConnection {
                capabilities: Vec::new(),
                reader: BufReader::new(reader),
                writer,
            };
            assert!(matches!(
                read_request(&mut conn).await,
                DaemonRequest::Handshake {
                    version: DAEMON_PROTOCOL_VERSION,
                    ..
                }
            ));
            reply(
                &mut conn,
                json!({
                    "type": "handshakeOk",
                    "version": DAEMON_PROTOCOL_VERSION,
                    "pid": 1,
                    "epoch": 7,
                    "capabilities": [],
                    "admissionTimeUnixMs": 1000
                }),
            )
            .await;

            let mut line = String::new();
            while conn.reader.read_line(&mut line).await.unwrap() > 0 {
                let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                match req {
                    DaemonRequest::GetCapabilities => {
                        peer_calls.fetch_add(1, Ordering::SeqCst);
                        reply(
                            &mut conn,
                            json!({
                                "type": "capabilitiesOk",
                                "capabilities": [
                                    ferryx_daemon::daemon::protocol::AGENT_LAUNCH_CAPABILITY,
                                    ferryx_daemon::daemon::protocol::PASTE_CANCEL_CAPABILITY
                                ]
                            }),
                        )
                        .await;
                    }
                    other => panic!("unexpected legacy capability probe request: {other:?}"),
                }
                line.clear();
            }
        };

        let action = async {
            assert!(fixture.client.supports_agent_launch().await);
            assert!(fixture.client.supports_paste_cancel().await);
            assert!(!fixture.client.supports_control_stream().await);
            assert!(!fixture.client.supports_setup_command().await);
            assert!(!fixture.client.supports_terminal_continue().await);
            // Repeated calls must reuse the merged capability set with no extra RPC.
            assert!(fixture.client.supports_agent_launch().await);
            assert!(!fixture.client.supports_control_stream().await);
            fixture.client.invalidate_cached_connections().await;
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(peer, action);
        })
        .await
        .unwrap();
        assert_eq!(get_caps_calls.load(Ordering::SeqCst), 1);
        drop(fixture.listener);
        fixture.root.close().unwrap();
    }
}

#[tokio::test]
async fn test_upgrade_invalidation_allows_subsequent_write_to_reconnect_freshly() {
    let fixture = Fixture::new().await;
    let session_id = "test-reconnect-session";

    #[cfg(unix)]
    let (client_stream, server_stream) = stream_pair();
    #[cfg(not(unix))]
    let (client_stream, server_stream) = stream_pair().await;

    let (reader, writer) = client_stream.into_split();
    drop(server_stream);

    fixture.client.local_connections.lock().insert(
        session_id.into(),
        Arc::new(LocalSessionSlot {
            connection: Mutex::new(Some(ActiveConnection {
                capabilities: Vec::new(),
                reader: BufReader::new(reader),
                writer,
            })),
            active_refs: std::sync::atomic::AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }),
    );

    fixture.client.invalidate_cached_connections().await;
    assert!(fixture.client.local_connections.lock().is_empty());

    let action = async {
        let resp = fixture
            .client
            .send_interactive_request(DaemonRequest::Write {
                session_id: session_id.into(),
                data: b"fresh write".to_vec(),
            })
            .await
            .unwrap();
        assert!(matches!(resp, DaemonResponse::WriteOk));
    };

    let peer = async {
        let mut connection = fixture.accept(false).await;
        assert!(matches!(
            read_request(&mut connection).await,
            DaemonRequest::Write { ref session_id, ref data }
                if session_id == "test-reconnect-session" && data == b"fresh write"
        ));
        reply(&mut connection, json!({ "type": "writeOk" })).await;
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(action, peer);
    })
    .await
    .unwrap();

    drop(fixture.listener);
    fixture.root.close().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn retiring_predecessor_handshake_reconnects_to_successor() {
    let fixture = Fixture::new().await;
    let predecessor = Arc::new(ferryx_daemon::daemon::server::DaemonServer::new());
    let (retired_tx, retired_rx) = tokio::sync::oneshot::channel();
    let retired_tx = std::sync::Mutex::new(Some(retired_tx));
    predecessor.handover_manager.set_retirement_action(move || {
        retired_tx.lock().unwrap().take().unwrap().send(()).unwrap();
    });
    predecessor
        .handover_manager
        .force_prepared_for_test(fixture.root.path().join("legacy.sock"));
    predecessor
        .handover_manager
        .commit_handover_v5(&Arc::new(ferryx_daemon::terminal::TerminalService::default()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), retired_rx)
        .await
        .unwrap()
        .unwrap();
    let peer = async {
        let (stream, _) = fixture.listener.accept().await.unwrap();
        predecessor.handle_client(stream).await;
        let mut successor = fixture.accept(false).await;
        assert!(matches!(
            read_request(&mut successor).await,
            DaemonRequest::Ping
        ));
        reply(&mut successor, json!({ "type": "pong" })).await;
    };
    let action = async {
        let mut connection = fixture.client.connect_and_handshake().await.unwrap();
        assert!(matches!(
            connection.request(&DaemonRequest::Ping).await.unwrap(),
            DaemonResponse::Pong
        ));
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(peer, action);
    })
    .await
    .unwrap();
    drop(fixture.listener);
    fixture.root.close().unwrap();
}

#[cfg(all(test, feature = "local-split-qa"))]
#[test]
fn qa_forwarder_socket_resolves_under_validated_task_owned_profile() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("task-profile");
    let data = profile.join("data");
    let runtime = profile.join("runtime");
    let forwarder = profile.join("forwarder");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(&forwarder).unwrap();
    let socket = forwarder.join("daemon.sock");

    let resolved = DaemonClient::resolve_qa_forwarder_socket_path_from(
        Some(&socket),
        Some(&data),
        Some(&runtime),
    );
    assert_eq!(resolved, Some(socket.clone()));
}

#[cfg(all(test, feature = "local-split-qa"))]
#[test]
fn qa_forwarder_socket_rejects_paths_outside_task_profile() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("task-profile");
    let data = profile.join("data");
    let runtime = profile.join("runtime");
    let outside = root.path().join("outside-forwarder");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let socket = outside.join("daemon.sock");

    let resolved = DaemonClient::resolve_qa_forwarder_socket_path_from(
        Some(&socket),
        Some(&data),
        Some(&runtime),
    );
    assert_eq!(resolved, None);
}
