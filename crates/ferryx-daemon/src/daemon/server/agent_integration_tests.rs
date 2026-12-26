use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;

async fn exchange(
    write_half: &mut OwnedWriteHalf,
    reader: &mut BufReader<OwnedReadHalf>,
    request: DaemonRequest,
) -> DaemonResponse {
    let mut json = serde_json::to_string(&request).unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    serde_json::from_str(line.trim()).unwrap()
}

/// Runs \`env\` in a new pane of \`server\` and returns everything it printed. The variable is
/// seeded as an inherited value so its absence proves Ferryx withheld it.
async fn pane_env(server: &DaemonServer) -> String {
    let mut cmd = portable_pty::CommandBuilder::new("/usr/bin/env");
    cmd.env(
        "FERRYX_AGENT_STATE_SOCKET",
        "/inherited/should-not-survive.sock",
    );
    let (_id, mut rx) = server
        .terminal_service
        .pty_manager()
        .spawn(cmd, 200, 50)
        .expect("spawn env pane");
    let mut out = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while let Some(chunk) = rx.recv().await {
            out.extend_from_slice(&chunk);
        }
    })
    .await
    .expect("env pane output ends when env exits");
    String::from_utf8_lossy(&out).into_owned()
}

fn server_at(dir: &Path) -> DaemonServer {
    DaemonServer::new_with_paths(
        Some(dir.join("remote-config.json")),
        Some(dir.join("remote-auth.json")),
    )
}

/// Runs `env` in a pane with no inherited herdr, returning what it printed.
async fn pane_env_without_user_herdr(server: &DaemonServer) -> String {
    let mut cmd = portable_pty::CommandBuilder::new("/usr/bin/env");
    cmd.env_remove("HERDR_ENV");
    let (_id, mut rx) = server
        .terminal_service
        .pty_manager()
        .spawn(cmd, 200, 50)
        .expect("spawn env pane");
    let mut out = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while let Some(chunk) = rx.recv().await {
            out.extend_from_slice(&chunk);
        }
    })
    .await
    .expect("env pane output ends when env exits");
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test]
async fn panes_get_herdr_env_exactly_when_they_get_the_agent_state_socket() {
    let data = tempfile::tempdir().unwrap();
    let server = server_at(data.path());
    let env = pane_env_without_user_herdr(&server).await;
    assert!(env.contains("HERDR_ENV=1"), "{env}");
    assert!(
        env.contains(&format!("HERDR_SOCKET_PATH={}", agent_state_socket_path())),
        "{env}"
    );
    let session = env
        .lines()
        .find_map(|line| line.trim().strip_prefix("FERRYX_SESSION_ID="))
        .expect("pane has a session id")
        .to_owned();
    assert!(env.contains(&format!("HERDR_PANE_ID={session}")), "{env}");

    server
        .agent_integration
        .set(false)
        .expect("disable integration");
    let env = pane_env_without_user_herdr(&server).await;
    assert!(
        env.contains("FERRYX_SESSION_ID="),
        "the pane ran env: {env}"
    );
    assert!(!env.contains("HERDR_"), "{env}");
}

#[tokio::test]
async fn a_crush_herdr_report_reaches_the_state_hub_and_is_answered() {
    let data = tempfile::tempdir().unwrap();
    let server = Arc::new(server_at(data.path()));
    let session_id = "crush-herdr-pane".to_string();
    let mut subscription = server.agent_states.subscribe(&session_id);
    let (client, server_side) = UnixStream::pair().unwrap();
    let task = tokio::spawn(Arc::clone(&server).serve_agent_state_connection(
        Arc::clone(&server.agent_states),
        server.session_service.clone(),
        server_side,
    ));
    let (read_half, mut write_half) = client.into_split();
    let mut reader = BufReader::new(read_half);
    let report = format!(
        "{{\"id\":\"crush:report:42\",\"method\":\"pane.report_agent\",\"params\":{{\"pane_id\":\"{session_id}\",\"source\":\"crush\",\"agent\":\"crush\",\"state\":\"blocked\",\"seq\":4,\"agent_session_id\":\"3df112d9-e56f-4f69-b8bb-c58b5d580e89\"}}}}\n"
    );
    write_half.write_all(report.as_bytes()).await.unwrap();

    let mut reply = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut reply))
        .await
        .expect("crush waits only 500 ms for its reply")
        .unwrap();
    let reply: serde_json::Value = serde_json::from_str(reply.trim()).expect("one JSON line");
    assert_eq!(reply["id"], "crush:report:42");

    let published = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let update = subscription.receiver.recv().await.expect("hub stays open");
            if update.state.session_id == session_id {
                return update.state;
            }
        }
    })
    .await
    .expect("the report must reach the hub");
    assert_eq!(published.state, "blocked");
    assert_eq!(published.agent.as_deref(), Some("crush"));
    assert_eq!(
        published
            .provider_session
            .map(|provider| provider.id)
            .as_deref(),
        Some("3df112d9-e56f-4f69-b8bb-c58b5d580e89")
    );
    drop(write_half);
    task.await.expect("connection ends when crush hangs up");
}

#[tokio::test]
async fn set_agent_integration_applies_to_new_panes_without_restart() {
    let data = tempfile::tempdir().unwrap();
    let server = Arc::new(server_at(data.path()));
    let (client, server_side) = UnixStream::pair().unwrap();
    let handler = Arc::clone(&server);
    let task = tokio::spawn(async move { handler.handle_client(server_side).await });
    let (read_half, mut write_half) = client.into_split();
    let mut reader = BufReader::new(read_half);

    let resp = exchange(
        &mut write_half,
        &mut reader,
        DaemonRequest::GetAgentIntegration,
    )
    .await;
    assert!(
        matches!(resp, DaemonResponse::AgentIntegrationOk { enabled: true }),
        "{resp:?}"
    );
    let env = pane_env(&server).await;
    assert!(
        env.contains(&format!(
            "FERRYX_AGENT_STATE_SOCKET={}",
            agent_state_socket_path()
        )),
        "{env}"
    );

    let resp = exchange(
        &mut write_half,
        &mut reader,
        DaemonRequest::SetAgentIntegration { enabled: false },
    )
    .await;
    assert!(
        matches!(resp, DaemonResponse::AgentIntegrationOk { enabled: false }),
        "{resp:?}"
    );
    let resp = exchange(
        &mut write_half,
        &mut reader,
        DaemonRequest::GetAgentIntegration,
    )
    .await;
    assert!(
        matches!(resp, DaemonResponse::AgentIntegrationOk { enabled: false }),
        "{resp:?}"
    );

    // Same daemon, no restart: the very next pane has no endpoint.
    let env = pane_env(&server).await;
    assert!(
        env.contains("FERRYX_SESSION_ID="),
        "the pane ran env: {env}"
    );
    assert!(!env.contains("FERRYX_AGENT_STATE_SOCKET"), "{env}");

    // The opt-out sits beside remote-config.json and survives a restart.
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(data.path().join("agent-integration.json")).unwrap())
            .unwrap();
    assert_eq!(saved, serde_json::json!({ "enabled": false }));
    assert!(!server_at(data.path()).agent_integration.enabled());
    task.abort();
}
