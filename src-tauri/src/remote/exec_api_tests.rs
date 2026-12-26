use crate::remote::auth::{DeviceAccessScope, DevicePermission};
use crate::remote::exec_api::*;
use crate::remote::server::machine_input_fixture::{Fixture, DEADLINE};
use axum::http::StatusCode;
use futures_util::{SinkExt, StreamExt};
use std::collections::BTreeMap;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error as WsError, Message};
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    #[tokio::test]
    async fn exec_stream_requires_machine_control_and_streams_stdout_stderr_stdin_exit() {
        let fixture = Fixture::new().await;
        let mirror_pin = fixture
            .state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Mirror)
            .unwrap();
        let (mirror_token, _) = fixture
            .state
            .auth_manager
            .exchange_pairing_code(&mirror_pin, "mirror")
            .unwrap();
        let mut req = format!(
            "{}{}",
            fixture.base.replace("http:", "ws:"),
            EXEC_SOCKET_TARGET
        )
        .into_client_request()
        .unwrap();
        req.headers_mut().insert(
            "authorization",
            format!("Bearer {mirror_token}").parse().unwrap(),
        );
        let Err(WsError::Http(resp)) =
            tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(req))
                .await
                .unwrap()
        else {
            panic!("mirror scope must be refused");
        };
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        #[cfg(unix)]
        {
            let mut req = format!(
                "{}{}",
                fixture.base.replace("http:", "ws:"),
                EXEC_SOCKET_TARGET
            )
            .into_client_request()
            .unwrap();
            req.headers_mut().insert(
                "authorization",
                format!("Bearer {}", fixture.token).parse().unwrap(),
            );
            let (mut ws, _) = tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(req))
                .await
                .unwrap()
                .unwrap();
            let start = ExecStartRequest {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "cat; echo out_line; echo err_line >&2; exit 7".into(),
                ],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
                close_stdin: false,
            };
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&start).unwrap().into(),
            ))
            .await
            .unwrap();
            let mut stdin_frame = vec![EXEC_FRAME_STDIN];
            stdin_frame.extend_from_slice(b"in_line\n");
            ws.send(tokio_tungstenite::tungstenite::Message::Binary(
                stdin_frame.into(),
            ))
            .await
            .unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&ExecClientControl::StdinEof)
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();

            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut exit = None;
            while let Some(frame) = tokio::time::timeout(DEADLINE, ws.next()).await.unwrap() {
                match frame.unwrap() {
                    tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                        if let Some((&ch, body)) = bytes.split_first() {
                            if ch == EXEC_FRAME_STDOUT {
                                stdout.extend_from_slice(body);
                            } else if ch == EXEC_FRAME_STDERR {
                                stderr.extend_from_slice(body);
                            }
                        }
                    }
                    tokio_tungstenite::tungstenite::Message::Text(txt) => {
                        let ctrl: ExecServerControl = serde_json::from_str(&txt).unwrap();
                        if let ExecServerControl::Exit { exit_code, .. } = ctrl {
                            exit = exit_code;
                            break;
                        }
                    }
                    tokio_tungstenite::tungstenite::Message::Close(_) => break,
                    _ => {}
                }
            }
            assert_eq!(String::from_utf8_lossy(&stdout), "in_line\nout_line\n");
            assert_eq!(String::from_utf8_lossy(&stderr), "err_line\n");
            assert_eq!(exit, Some(7));
        }

        fixture.cleanup().await;
    }

    /// Covers the whole drain window plus a loaded CI host; per-frame waits use it too.
    const EXEC_TEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

    fn frame_body(message: Option<axum::extract::ws::Message>) -> Vec<u8> {
        match message {
            Some(axum::extract::ws::Message::Binary(bytes)) => bytes[1..].to_vec(),
            other => panic!("expected an output frame, got {other:?}"),
        }
    }

    /// Output a reader has taken from its pipe is delivered however long the client takes to
    /// accept it; only a pipe that stays silent past the drain window after the exit ends the
    /// reader, and before the exit no window applies at all.
    #[tokio::test(start_paused = true)]
    async fn output_reader_delivers_what_it_read_and_ends_only_on_pipe_silence() {
        use tokio::io::AsyncWriteExt;

        let (mut writer, pipe) = tokio::io::duplex(64);
        let (tx, mut rx) = mpsc::channel(1);
        let (exited_tx, exited_rx) = tokio::sync::watch::channel(false);
        // The client is not reading: the queue is already full.
        tx.send(axum::extract::ws::Message::Binary(
            vec![EXEC_FRAME_STDOUT, b'a'].into(),
        ))
        .await
        .unwrap();
        let reader = spawn_output_reader(pipe, EXEC_FRAME_STDOUT, &tx, &exited_rx);

        // Before the exit a silent pipe is fine.
        tokio::time::advance(EXEC_OUTPUT_DRAIN_TIMEOUT * 3).await;
        writer.write_all(b"b").await.unwrap();
        exited_tx.send_replace(true);
        // The reader holds `b` while the queue stays full far past the drain window.
        tokio::time::advance(EXEC_OUTPUT_DRAIN_TIMEOUT * 3).await;
        assert!(!reader.is_finished());

        assert_eq!(frame_body(rx.recv().await), b"a");
        assert_eq!(frame_body(rx.recv().await), b"b");
        // The writer end stays open but silent, like a grandchild holding the pipe.
        assert!(!reader.await.unwrap(), "a silent pipe ends the reader");
        drop(writer);
    }

    #[tokio::test]
    async fn output_reader_reports_a_closed_pipe_as_drained() {
        let (writer, pipe) = tokio::io::duplex(64);
        let (tx, _rx) = mpsc::channel(1);
        let (_exited_tx, exited_rx) = tokio::sync::watch::channel(true);
        drop(writer);
        let reader = spawn_output_reader(pipe, EXEC_FRAME_STDOUT, &tx, &exited_rx);
        assert!(reader.await.unwrap());
    }

    type ExecTestSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

    async fn connect_exec(fixture: &Fixture) -> ExecTestSocket {
        let mut req = format!(
            "{}{}",
            fixture.base.replace("http:", "ws:"),
            EXEC_SOCKET_TARGET
        )
        .into_client_request()
        .unwrap();
        req.headers_mut().insert(
            "authorization",
            format!("Bearer {}", fixture.token).parse().unwrap(),
        );
        tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(req))
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn send_text(ws: &mut ExecTestSocket, text: String) {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(text.into()))
            .await
            .unwrap();
    }

    /// Reads frames until the next control frame, collecting stdout on the way.
    async fn next_control(ws: &mut ExecTestSocket, stdout: &mut Vec<u8>) -> ExecServerControl {
        loop {
            let frame = tokio::time::timeout(EXEC_TEST_DEADLINE, ws.next())
                .await
                .expect("exec frame within the deadline")
                .expect("exec stream still open")
                .unwrap();
            match frame {
                tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                    if let Some((&EXEC_FRAME_STDOUT, body)) = bytes.split_first() {
                        stdout.extend_from_slice(body);
                    }
                }
                tokio_tungstenite::tungstenite::Message::Text(text) => {
                    return serde_json::from_str(&text).unwrap();
                }
                other => panic!("unexpected exec frame {other:?}"),
            }
        }
    }

    fn start_frame(command: &str, args: &[&str], cwd: Option<&str>, close_stdin: bool) -> String {
        serde_json::to_string(&ExecStartRequest {
            command: command.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: cwd.map(str::to_owned),
            workspace_id: None,
            env: BTreeMap::new(),
            close_stdin,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn relative_cwd_without_workspace_is_rejected() {
        let fixture = Fixture::new().await;
        let mut ws = connect_exec(&fixture).await;
        send_text(
            &mut ws,
            start_frame("true", &[], Some("relative/dir"), true),
        )
        .await;
        let control = next_control(&mut ws, &mut Vec::new()).await;
        assert!(
            matches!(&control, ExecServerControl::Error { code, .. } if code == "INVALID_PATH"),
            "{control:?}"
        );
        fixture.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unknown_signal_and_malformed_control_are_rejected_without_ending_the_job() {
        let fixture = Fixture::new().await;
        let mut ws = connect_exec(&fixture).await;
        send_text(&mut ws, start_frame("/bin/cat", &[], None, false)).await;
        let bogus = ExecClientControl::Signal {
            signal: "BOGUS".into(),
        };
        send_text(&mut ws, serde_json::to_string(&bogus).unwrap()).await;
        let control = next_control(&mut ws, &mut Vec::new()).await;
        assert!(
            matches!(&control, ExecServerControl::Error { code, .. } if code == "INVALID_SIGNAL"),
            "{control:?}"
        );
        send_text(&mut ws, r#"{"type":"nope"}"#.to_owned()).await;
        let control = next_control(&mut ws, &mut Vec::new()).await;
        assert!(
            matches!(&control, ExecServerControl::Error { code, .. } if code == "INVALID_REQUEST"),
            "{control:?}"
        );
        // `cat` was not signalled: it still runs and exits cleanly on stdin EOF.
        send_text(
            &mut ws,
            serde_json::to_string(&ExecClientControl::StdinEof).unwrap(),
        )
        .await;
        let control = next_control(&mut ws, &mut Vec::new()).await;
        assert_eq!(
            control,
            ExecServerControl::Exit {
                exit_code: Some(0),
                signal: None,
            }
        );
        fixture.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_grandchild_holding_stdout_cannot_block_exit_and_dies_with_the_job() {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;

        let fixture = Fixture::new().await;
        let fifo = fixture.root.path().join("grandchild.fifo");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        // The read end sees EOF only once every writer is gone. The only writer left after the
        // shell exits is the backgrounded `sleep`, so EOF proves it was killed.
        let reader = tokio::task::spawn_blocking({
            let fifo = fifo.clone();
            move || {
                let mut buf = Vec::new();
                std::fs::File::open(&fifo)
                    .and_then(|mut file| file.read_to_end(&mut buf))
                    .map(|_| buf)
            }
        });

        let mut ws = connect_exec(&fixture).await;
        let fifo_arg = fifo.to_str().unwrap();
        let script = r#"exec 3>"$1"; sleep 600 & echo hi"#;
        let start = start_frame("/bin/sh", &["-c", script, "sh", fifo_arg], None, true);
        send_text(&mut ws, start).await;
        let mut stdout = Vec::new();
        let control = next_control(&mut ws, &mut stdout).await;
        assert_eq!(
            control,
            ExecServerControl::Exit {
                exit_code: Some(0),
                signal: None,
            }
        );
        assert_eq!(String::from_utf8_lossy(&stdout), "hi\n");

        let written = tokio::time::timeout(EXEC_TEST_DEADLINE, reader)
            .await
            .expect("the backgrounded sleep is killed with the job")
            .unwrap()
            .unwrap();
        assert!(written.is_empty());
        fixture.cleanup().await;
    }
