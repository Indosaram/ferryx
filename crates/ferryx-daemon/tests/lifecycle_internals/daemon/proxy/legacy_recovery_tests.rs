use super::*;
use futures_util::StreamExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

fn status(state: &str, generation: u64, cursor: u64, failure: serde_json::Value) -> String {
    serde_json::json!({
            "type": "remoteStatus", "sessionId": "s", "state": state, "generation": generation,
            "failure": failure, "replayGap": null,
            "descriptor": {"backendSessionId": "s", "hostId": "host", "remoteCursor": cursor.to_string()},
        })
        .to_string()
}

/// Fake predecessor: answers handshakes, `RemoteSessionDetails` with a live session, and an
/// `Attach` with `attachOk` followed by `frames`.
fn fake_predecessor(listener: UnixListener, frames: Vec<String>) -> tokio::task::JoinHandle<()> {
    let details: crate::terminal::remote::RemoteSessionDetails = serde_json::from_value(serde_json::json!({
            "descriptor": {
                "backendSessionId": "s",
                "target": {"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"target-s"},
                "config": {"host":{"id":"host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"ssh:abcd","projectPath":"/project","worktree":null,"agentIdentity":null},
                "clientRequestId": "s-request", "remoteCursor": "0", "cols": 80, "rows": 24
            },
            "state": "connected", "generation": 1, "attempts": 0, "failure": null, "replayGap": null, "pid": null
        }))
        .unwrap();
    let details_line = serde_json::to_string(&DaemonResponse::RemoteSessionDetailsOk {
        details: Some(Box::new(details)),
        legacy_direct_ssh: false,
        paired: None,
    })
    .unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let frames = frames.clone();
            let details_line = details_line.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut reply = match serde_json::from_str::<DaemonRequest>(&line) {
                        Ok(DaemonRequest::Handshake { .. }) => {
                            "{\"type\":\"handshakeOk\",\"version\":3,\"pid\":1,\"epoch\":1}"
                                .to_string()
                        }
                        Ok(DaemonRequest::RemoteSessionDetails { .. }) => details_line.clone(),
                        Ok(DaemonRequest::Attach { .. }) => {
                            let mut lines = vec!["{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"s\",\"startSequence\":null,\"endSequence\":null,\"gap\":null,\"history\":\"\"}".to_string()];
                            lines.extend(frames.iter().cloned());
                            lines.join("\n")
                        }
                        _ => return,
                    };
                    reply.push('\n');
                    if write.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    })
}

#[tokio::test]
async fn legacy_status_dedup_recovery_yields_only_state_or_generation_changes() {
    use crate::remote::backend::RemoteRecoveryStatus;
    use crate::terminal::remote::RemoteConnectionState as S;
    use std::os::unix::fs::PermissionsExt;
    let null = serde_json::Value::Null;
    let failure = serde_json::json!({"kind":"transport","message":"reset"});
    let output = |sequence: u64| {
        serde_json::json!({"type":"output","sessionId":"s","sequence":sequence,"data":"eA=="})
            .to_string()
    };
    let mut frames = Vec::new();
    for cursor in 0..500u64 {
        frames.push(status("connected", 1, cursor, null.clone()));
        frames.push(output(cursor + 1));
    }
    frames.extend([
        status("reconnecting", 1, 500, null.clone()),
        status("reconnecting", 1, 501, failure.clone()),
        status("reconnecting", 2, 502, failure.clone()),
        status("reconnecting", 2, 503, failure),
        "{\"type\":\"exit\",\"sessionId\":\"s\",\"exitCode\":0}".to_string(),
        // Never read: exit ends the stream.
        status("expired", 3, 504, null),
    ]);
    let dir = tempfile::Builder::new()
        .prefix("fx")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("daemon.sock");
    let predecessor = fake_predecessor(UnixListener::bind(&path).unwrap(), frames);
    let peer = LegacyPeer::new(path, vec!["s".into()]);
    let stream = peer
        .recovery("s")
        .await
        .unwrap()
        .expect("a live predecessor session has a recovery stream");
    let statuses: Vec<RemoteRecoveryStatus> =
        tokio::time::timeout(Duration::from_secs(10), stream.collect())
            .await
            .expect("the recovery stream must end at the exit frame");
    // The shared feed is a watch channel, so a reader may skip an intermediate transition, but
    // it must never see the same status twice in a row and must end on the last one.
    assert!(
        statuses.windows(2).all(|pair| pair[0] != pair[1]),
        "a repeated status reached the reader: {statuses:?}"
    );
    assert_eq!(
        statuses.last(),
        Some(&RemoteRecoveryStatus {
            state: S::Reconnecting,
            generation: 2
        })
    );
    predecessor.abort();
}
