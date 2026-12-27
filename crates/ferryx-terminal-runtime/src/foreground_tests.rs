//! Foreground detection wired to the daemon's agent state hub, which lives in the backend.

#[cfg(unix)]
use super::foreground::{inspect, AgentProcessEdge, Foreground, ProcessTransition};

/// Waits for a marker the pane itself emits, so no assertion rests on a delay.
#[cfg(unix)]
async fn output_until(rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>, marker: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut output = Vec::new();
        while let Some(chunk) = rx.recv().await {
            output.extend(chunk);
            if String::from_utf8_lossy(&output).contains(marker) {
                return;
            }
        }
        panic!("PTY closed before {marker}");
    })
    .await
    .expect("PTY protocol marker");
}

#[cfg(unix)]
#[tokio::test]
async fn real_pty_agent_exit_releases_without_further_agent_output() {
    use ferryx_daemon_client::daemon::agent_state::{AgentState, AgentStateHub};
    use portable_pty::CommandBuilder;
    use std::sync::Arc;
    use std::time::Duration;

    let (directory, script) = ferryx_foundation::blocking::run_blocking(|| {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("omo");
        std::fs::write(&script, "printf 'AGENT_READY>'\nread answer\n").unwrap();
        Ok((directory, script))
    })
    .await
    .unwrap();
    let manager = ferryx_terminal::PtyManager::new();
    let mut command = CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    let (id, mut output) = manager.spawn(command, 80, 24).unwrap();
    let session = manager.get_session(&id).unwrap();
    // The output receiver exists before any action. Each marker is a protocol
    // handshake, not a timing delay; the agent then blocks silently in read.
    // The marker is split in the command so its echo (by the tty before `stty -echo`
    // applies, or by readline) cannot match: only the prompt drawn after the line ran can.
    session
        .write_input(b"stty -echo; PS1='SHELL_''READY>'\n")
        .unwrap();
    output_until(&mut output, "SHELL_READY>").await;
    session
        .write_input(format!("/bin/sh '{}'\n", script.display()).as_bytes())
        .unwrap();
    output_until(&mut output, "AGENT_READY>").await;
    let hub = Arc::new(AgentStateHub::default());
    hub.publish_canonical(AgentState {
        session_id: id.clone(),
        state: "working".into(),
        agent: Some("omo".into()),
        provider_session: None,
        detail: None,
        origin: ferryx_daemon_client::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
    let mut states = hub.subscribe(&id);
    let mut transition = ProcessTransition::default();
    for _ in 0..2 {
        let session = Arc::clone(&session);
        let observed =
            ferryx_foundation::blocking::run_blocking(move || Ok(inspect(&session).unwrap()))
                .await
                .unwrap();
        assert!(
            matches!(observed, Some(Foreground::Agent { .. })),
            "{observed:?}"
        );
        assert_ne!(
            transition.observe(observed),
            Some(AgentProcessEdge::Released)
        );
    }
    assert!(matches!(
        states.receiver.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    session.write_input(b"done\n").unwrap();
    output_until(&mut output, "SHELL_READY>").await;
    let inspect_session = Arc::clone(&session);
    let observed =
        ferryx_foundation::blocking::run_blocking(move || Ok(inspect(&inspect_session).unwrap()))
            .await
            .unwrap();
    assert_eq!(observed, Some(Foreground::Shell));
    assert_eq!(
        transition.observe(observed),
        Some(AgentProcessEdge::Released)
    );
    hub.release_foreground(&id);
    let released = tokio::time::timeout(Duration::from_secs(1), states.receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(released.state.state, "idle");
    session.write_input(b"exit\n").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while output.recv().await.is_some() {}
    })
    .await
    .unwrap();
    drop(directory);
}
