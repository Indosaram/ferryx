//! Long-lived DAG and mail subscription streams.

use super::*;

impl DaemonServer {
    /// Streams a paired workspace's DAG from the authenticated remote host.
    ///
    /// The desktop daemon owns no copy of that journal, so it forwards frames the
    /// host pushes and translates them into the same stream messages a local
    /// subscription produces. `project_path` on every forwarded frame is the root
    /// the *remote* resolved, never a local path.
    pub(super) async fn serve_paired_dag_stream<R, W>(
        &self,
        reader: &mut R,
        write_half: &mut W,
        workspace_id: String,
        binding: crate::daemon::protocol::PairedDagBinding,
    ) where
        R: tokio::io::AsyncBufReadExt + Unpin,
        W: tokio::io::AsyncWriteExt + Unpin,
    {
        use futures_util::StreamExt;

        let stream = crate::paired_host::client::MachineClient::new()
            .attach_dag(
                &self.paired_hosts,
                binding.host_id.clone(),
                binding.generation,
                &binding.remote_workspace_id,
            )
            .await;
        let mut stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                // The code alone left an unreadable trail: `HOST_UNAVAILABLE` is produced by
                // both a relay 409 and a transport failure, so without the host and the
                // underlying message there was no way to tell which machine broke or why.
                tracing::warn!(
                    code = %error.code,
                    workspace_id = %workspace_id,
                    host_id = %binding.host_id,
                    generation = binding.generation.0,
                    http_status = error.machine_error.as_deref().and_then(|e| e.details.get("httpStatus")).and_then(serde_json::Value::as_u64).map(|v| v.to_string()).unwrap_or_else(|| "-".to_owned()),
                    machine_error = error.machine_error.as_deref().map(|e| e.message.as_str()).unwrap_or("-"),
                    "Paired DAG attach refused"
                );
                let message = DaemonResponse::Error {
                    message: error.code.clone(),
                    code: Some(error.code),
                    details: None,
                };
                if let Ok(mut json) = serde_json::to_string(&message) {
                    json.push('\n');
                    let _ = write_half.write_all(json.as_bytes()).await;
                    let _ = write_half.flush().await;
                }
                return;
            }
        };

        let mut client_lines = reader.lines();
        loop {
            tokio::select! {
                frame = stream.socket.next() => {
                    let Some(Ok(frame)) = frame else { break };
                    let text = match frame {
                        tokio_tungstenite::tungstenite::Message::Text(text) => text,
                        tokio_tungstenite::tungstenite::Message::Close(_) => break,
                        _ => continue,
                    };
                    let Ok(parsed) = serde_json::from_str::<crate::remote::dag_api::DagFrame>(&text) else {
                        continue;
                    };
                    let message = match parsed {
                        crate::remote::dag_api::DagFrame::DagInventory { project_path, runs, .. } => {
                            DaemonStreamMessage::DagInventory {
                                workspace_id: std::borrow::Cow::Borrowed(&workspace_id),
                                project_path: std::borrow::Cow::Owned(project_path),
                                runs,
                            }
                        }
                        crate::remote::dag_api::DagFrame::DagRunUpdated { project_path, snapshot, .. } => {
                            DaemonStreamMessage::DagRunUpdated {
                                workspace_id: std::borrow::Cow::Borrowed(&workspace_id),
                                project_path: std::borrow::Cow::Owned(project_path),
                                snapshot,
                            }
                        }
                        crate::remote::dag_api::DagFrame::DagError { code } => {
                            tracing::warn!(%code, workspace_id = %workspace_id, "Paired DAG stream reported an error");
                            break;
                        }
                    };
                    if let Ok(mut json) = serde_json::to_string(&message) {
                        json.push('\n');
                        if write_half.write_all(json.as_bytes()).await.is_err()
                            || write_half.flush().await.is_err()
                        {
                            break;
                        }
                    }
                }
                line = client_lines.next_line() => {
                    match line {
                        Ok(Some(line)) => {
                            if let Ok(DaemonRequest::UnsubscribeDag { .. }) = serde_json::from_str::<DaemonRequest>(&line) {
                                let mut unsub_ok = serde_json::to_string(&DaemonResponse::UnsubscribeDagOk).unwrap();
                                unsub_ok.push('\n');
                                let _ = write_half.write_all(unsub_ok.as_bytes()).await;
                                let _ = write_half.flush().await;
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            }
        }
        // Closing the socket is what stops the remote watcher; dropping alone would
        // leave the host streaming until its own transfer timeout.
        let _ = stream.socket.close(None).await;
    }

    pub(super) async fn serve_mail_stream_passive<R, W>(&self, reader: &mut R, write_half: &mut W)
    where
        R: tokio::io::AsyncBufReadExt + Unpin,
        W: tokio::io::AsyncWriteExt + Unpin,
    {
        let events = if let Some(events) = crate::daemon::mail_service::current_events() {
            events
        } else if crate::daemon::mail_service::open_if_configured().await {
            match crate::daemon::mail_service::current_events() {
                Some(events) => events,
                None => return,
            }
        } else {
            let mut line = String::new();
            let opened = loop {
                line.clear();
                tokio::select! {
                    events = crate::daemon::mail_service::wait_until_opened() => break Some(events),
                    read = reader.read_line(&mut line) => {
                        match read {
                            Ok(0) | Err(_) => break None,
                            Ok(_) => continue,
                        }
                    }
                }
            };
            let Some(events) = opened else {
                return;
            };
            for bootstrap in [
                ferryx_mail_proto::MailEvent::Lifecycle {
                    state: "ready".into(),
                    generation: 1,
                },
                ferryx_mail_proto::MailEvent::AccountsChanged {
                    account_id: String::new(),
                },
            ] {
                if let Ok(mut json) =
                    serde_json::to_string(&DaemonStreamMessage::Mail { event: bootstrap })
                {
                    json.push('\n');
                    if write_half.write_all(json.as_bytes()).await.is_err()
                        || write_half.flush().await.is_err()
                    {
                        return;
                    }
                }
            }
            events
        };
        self.serve_mail_stream(reader, write_half, events.subscribe())
            .await;
    }

    /// Writes every mail event as a `DaemonStreamMessage::Mail` line until the client closes
    /// its half or a write fails. A subscriber that falls behind the channel receives a synthetic
    /// `AccountsChanged` refresh signal so it never drifts silently.
    pub(super) async fn serve_mail_stream<R, W>(
        &self,
        reader: &mut R,
        write_half: &mut W,
        mut events: tokio::sync::broadcast::Receiver<ferryx_mail_proto::MailEvent>,
    ) where
        R: tokio::io::AsyncBufReadExt + Unpin,
        W: tokio::io::AsyncWriteExt + Unpin,
    {
        let mut client_lines = reader.lines();
        loop {
            tokio::select! {
                event = events.recv() => {
                    let event = match event {
                        Ok(event) => event,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "mail subscriber fell behind; emitting refresh");
                            ferryx_mail_proto::MailEvent::AccountsChanged {
                                account_id: String::new(),
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    let Ok(mut json) = serde_json::to_string(&DaemonStreamMessage::Mail { event }) else { continue };
                    json.push('\n');
                    if write_half.write_all(json.as_bytes()).await.is_err() || write_half.flush().await.is_err() {
                        break;
                    }
                }
                line = client_lines.next_line() => {
                    if !matches!(line, Ok(Some(_))) {
                        break;
                    }
                }
            }
        }
    }

    pub(super) async fn serve_dag_stream<R, W>(
        &self,
        reader: &mut R,
        write_half: &mut W,
        workspace_id: String,
        project_path: String,
    ) where
        R: tokio::io::AsyncBufReadExt + Unpin,
        W: tokio::io::AsyncWriteExt + Unpin,
    {
        let ppath = project_path.clone();
        let runs = ferryx_foundation::blocking::run_blocking(move || {
            Ok(crate::daemon::dag_service::scan_project_inventory(
                std::path::Path::new(&ppath),
            ))
        })
        .await
        .unwrap_or_default();

        let inv_msg = DaemonStreamMessage::DagInventory {
            workspace_id: std::borrow::Cow::Borrowed(&workspace_id),
            project_path: std::borrow::Cow::Borrowed(&project_path),
            runs,
        };
        if let Ok(mut inv_json) = serde_json::to_string(&inv_msg) {
            inv_json.push('\n');
            if write_half.write_all(inv_json.as_bytes()).await.is_err()
                || write_half.flush().await.is_err()
            {
                return;
            }
        }

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(100);
        let watcher_handle = crate::dag::watcher::spawn_dag_watcher(
            std::path::PathBuf::from(&project_path),
            event_tx,
        );

        let mut client_lines = reader.lines();
        loop {
            tokio::select! {
                maybe_event = event_rx.recv() => {
                    match maybe_event {
                        Some((_, snapshot)) => {
                            let update_msg = DaemonStreamMessage::DagRunUpdated {
                                workspace_id: std::borrow::Cow::Borrowed(&workspace_id),
                                project_path: std::borrow::Cow::Borrowed(&project_path),
                                snapshot: Box::new(snapshot),
                            };
                            if let Ok(mut update_json) = serde_json::to_string(&update_msg) {
                                update_json.push('\n');
                                if write_half.write_all(update_json.as_bytes()).await.is_err()
                                    || write_half.flush().await.is_err()
                                {
                                    break;
                                }
                            }
                        }
                        None => break,
                    }
                }
                res = client_lines.next_line() => {
                    match res {
                        Ok(Some(line)) => {
                            if let Ok(DaemonRequest::UnsubscribeDag { .. }) = serde_json::from_str::<DaemonRequest>(&line) {
                                let mut unsub_ok = serde_json::to_string(&DaemonResponse::UnsubscribeDagOk).unwrap();
                                unsub_ok.push('\n');
                                let _ = write_half.write_all(unsub_ok.as_bytes()).await;
                                let _ = write_half.flush().await;
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            }
        }
        watcher_handle.abort();
    }
}
