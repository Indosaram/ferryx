use super::*;
use crate::daemon::AgentStateOrigin;

/// Plan task 9 QA (line 159: "the session leaves Working", not "the PTY exits"): with no hub
/// open, an agent-control Stop reaches a real pane, whose program answers ESC by reporting
/// `idle` over OSC 7501; the observed session leaves Working while the PTY stays alive.
#[tokio::test]
async fn a_stop_with_no_hub_takes_a_working_session_out_of_working() {
    use crate::agent_control::{AgentControlOp, AgentControlState};
    assert!(
        !crate::hub_runtime::supervisor_available(),
        "no hub is open in this test"
    );
    let (directory, script) = ferryx_foundation::blocking::run_blocking(|| {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("stoppable");
        std::fs::write(
            &script,
            "printf '\\033]7501;state=working:app=e2e\\033\\\\'\nstty raw -echo\ndd bs=1 count=1 >/dev/null 2>&1\nprintf '\\033]7501;state=idle:app=e2e\\033\\\\'\nsleep 30\n",
        )
        .unwrap();
        Ok((directory, script))
    })
    .await
    .unwrap();
    let server = Arc::new(DaemonServer::new());
    let mut command = portable_pty::CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    let (id, _lifecycle) = server
        .terminal_service
        .spawn_resolved_with_id(
            uuid::Uuid::new_v4().to_string(),
            command,
            80,
            24,
            crate::terminal::pty::ResolvedSpawnContext {
                root: directory.path().to_owned(),
                cwd: directory.path().to_owned(),
                managed_workspace_id: None,
            },
        )
        .unwrap();
    server.remote_state.agent_observers.watch(&id);
    // Subscribed before the program starts, so neither transition can be missed.
    let mut observations = server.remote_state.agent_events.subscribe();
    server
        .terminal_service
        .write_input(&id, format!("/bin/sh '{}'\n", script.display()).as_bytes())
        .unwrap();
    let mut wait_for = async |wanted_working: bool| {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match observations.recv().await {
                    Ok(observation)
                        if observation.session_id == id
                            && (observation.state == AgentControlState::Working)
                                == wanted_working =>
                    {
                        return observation;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        panic!("observation bus closed")
                    }
                }
            }
        })
        .await
        .expect("the awaited state transition")
    };
    wait_for(true).await;

    let stopped = crate::remote::server::agent_control_service::handle(
        &server.remote_state,
        AgentControlOp::Stop {
            session_id: id.clone(),
            request_id: None,
        },
    )
    .await
    .expect("the stop is accepted with no hub");
    assert_eq!(stopped["receipt"]["stage"], "accepted", "{stopped}");

    let left = wait_for(false).await;
    assert_ne!(left.state, AgentControlState::Working);
    assert!(
        server.terminal_service.get_session(&id).is_some(),
        "Stop ends the work, not the PTY"
    );
    server.terminal_service.close_session(&id).await.unwrap();
    drop(directory);
}

/// The "still starting" gate (A11): a real quiet agent in a real pane, read idle by the real
/// observer before the daemon noted it as the pane's agent, and never read again, accepts its
/// first message, with no other input before it. Its agent state comes from the process table
/// (no hook), published here after its idle screen was read, the order the race produces.
#[cfg(unix)]
#[tokio::test]
async fn a_quiet_agent_read_idle_before_its_presence_takes_its_first_message() {
    use crate::agent_control::delivery::TypingMode;
    use crate::agent_control::AgentControlState;
    let (directory, script) = ferryx_foundation::blocking::run_blocking(|| {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("quiet-agent");
        std::fs::write(
            &script,
            "printf 'STANDIN-READY\\n> '\nIFS= read -r line\nprintf 'GOT[%s]\\nGOT-END\\n' \"$line\"\nexec sleep 60\n",
        )
        .unwrap();
        Ok((directory, script))
    })
    .await
    .unwrap();
    let server = Arc::new(DaemonServer::new());
    let mut command = portable_pty::CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    let (id, _lifecycle) = server
        .terminal_service
        .spawn_resolved_with_id(
            uuid::Uuid::new_v4().to_string(),
            command,
            80,
            24,
            crate::terminal::pty::ResolvedSpawnContext {
                root: directory.path().to_owned(),
                cwd: directory.path().to_owned(),
                managed_workspace_id: None,
            },
        )
        .unwrap();
    server.remote_state.agent_observers.watch(&id);
    let (_, mut output) = server.terminal_service.attach(&id).unwrap();
    let mut observations = server.remote_state.agent_events.subscribe();
    server
        .terminal_service
        .write_input(&id, format!("/bin/sh '{}'\n", script.display()).as_bytes())
        .unwrap();
    let mut seen = Vec::new();
    let mut until_output = async |marker: &[u8]| {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !seen.windows(marker.len()).any(|window| window == marker) {
                seen.extend_from_slice(&output.recv().await.unwrap().bytes);
            }
        })
        .await
        .expect("the pane's output");
    };
    until_output(b"STANDIN-READY").await;
    // The observer reads the agent's idle screen.
    let ready_at = server.remote_state.agent_events.head();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match observations.recv().await {
                Ok(observation)
                    if observation.session_id == id
                        && observation.sequence > ready_at
                        && observation.state == AgentControlState::Idle =>
                {
                    return;
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("observation bus closed"),
            }
        }
    })
    .await
    .expect("the agent's idle screen is read");
    // Only now does the daemon name the pane's agent, from its process table.
    server.session_service.agent_state_hub().publish_canonical(
        crate::daemon::agent_state::AgentState {
            session_id: id.clone(),
            state: "idle".into(),
            agent: Some("omo".into()),
            provider_session: None,
            detail: None,
            origin: AgentStateOrigin::ProcessObserved,
            outcome: None,
            kind: None,
        },
    );

    crate::remote::server::agent_control_service::typing_gate::wait_admissible(
        &server.remote_state,
        &id,
        None,
        TypingMode::Explicit,
        Duration::from_secs(10),
    )
    .await
    .expect("the quiet agent is admitted without any newer reading or input");
    crate::remote::server::agent_control_service::send_text(
        &server.remote_state,
        id.clone(),
        "first message".into(),
        Some("quiet-first-1".into()),
        None,
        TypingMode::Explicit,
    )
    .await
    .expect("the first message is typed");
    until_output(b"GOT-END").await;
    let got = String::from_utf8_lossy(&seen).into_owned();
    let answer = &got[got.rfind("GOT[").expect("the agent read a line")..];
    assert!(answer.contains("first message"), "{got:?}");
    server.terminal_service.close_session(&id).await.unwrap();
    drop(directory);
}

/// F3: a session that first shows up after the desktop subscribed reaches the desktop as a
/// `panel.session` `supervisor_panel_event` carrying its fleet entry, so the panel grows the
/// row without a reload. The desktop receiver is subscribed before the pane exists.
#[tokio::test]
async fn a_session_observed_after_subscribe_reaches_the_desktop_panel() {
    let directory = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let server = Arc::new(DaemonServer::new());
    let mut desktop = server.remote_event_tx.subscribe();
    let mut command = portable_pty::CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    let (id, _lifecycle) = server
        .terminal_service
        .spawn_resolved_with_id(
            uuid::Uuid::new_v4().to_string(),
            command,
            80,
            24,
            crate::terminal::pty::ResolvedSpawnContext {
                root: directory.path().to_owned(),
                cwd: directory.path().to_owned(),
                managed_workspace_id: None,
            },
        )
        .unwrap();
    server
        .remote_state
        .agent_events
        .publish(crate::agent_control::events::ObservationDraft {
            session_id: id.clone(),
            state: crate::agent_control::AgentControlState::Working,
            state_source: crate::agent_control::AgentStateSource::Screen,
            tier: crate::agent_control::AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some("late-rev".into()),
            workspace_id: None,
            outcome: None,
            lease_expires_at_ms: None,
            interrupted: false,
        });
    let wanted = format!(
        "{}:{id}",
        crate::remote::reference_chat::files::reference_host_id()
    );
    let event = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match desktop.recv().await {
                Ok(event)
                    if event.event == SUPERVISOR_PANEL_EVENT
                        && event.payload["type"] == "panel.session"
                        && event.payload["sessionRef"] == wanted.as_str() =>
                {
                    return event;
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("the desktop stream closed"),
            }
        }
    })
    .await
    .expect("a late session reaches the desktop panel as panel.session");
    assert_eq!(event.payload["session"]["sessionRef"], wanted.as_str());

    server.terminal_service.close_session(&id).await.unwrap();
    drop(directory);
}

/// F4: an agent killed mid-turn shows `health: failed` from telemetry alone. A real PTY runs
/// an agent-named program that reports `working` and is SIGKILLed; the observer sees the
/// shell take the foreground back and the owner panel channel (subscribed BEFORE the kill)
/// carries a `panel.session` frame with the failed health. No supervisor text is involved.
#[tokio::test]
async fn a_killed_agent_publishes_a_failed_panel_session_from_telemetry_alone() {
    let (directory, script) = ferryx_foundation::blocking::run_blocking(|| {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("omo");
        std::fs::write(&script, "printf 'AGENT_PID=%s;PIDEND' $$\nread answer\n").unwrap();
        Ok((directory, script))
    })
    .await
    .unwrap();
    let server = Arc::new(DaemonServer::new());
    let mut command = portable_pty::CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    let (id, _lifecycle) = server
        .terminal_service
        .spawn_resolved_with_id(
            uuid::Uuid::new_v4().to_string(),
            command,
            80,
            24,
            crate::terminal::pty::ResolvedSpawnContext {
                root: directory.path().to_owned(),
                cwd: directory.path().to_owned(),
                managed_workspace_id: None,
            },
        )
        .unwrap();
    let (_history, output) = server
        .terminal_service
        .output_hub()
        .observe_for_test(&id)
        .unwrap();
    let collect_until = |marker: &'static str| {
        let mut output = output.resubscribe();
        async move {
            let mut text = String::new();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match output.recv().await {
                        Ok(chunk) => text.push_str(&String::from_utf8_lossy(&chunk.bytes)),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            panic!("PTY closed before {}", marker)
                        }
                    }
                    if text.contains(marker) {
                        return text;
                    }
                }
            })
            .await
            .expect("pane marker")
        }
    };
    // Each wait subscribes when it is created, before the input that produces its marker.
    let shell_ready = collect_until("SHELL_READY>");
    server
        .terminal_service
        .write_input(&id, b"stty -echo; PS1='SHELL_''READY>'\n")
        .unwrap();
    shell_ready.await;
    let agent_ready = collect_until("PIDEND");
    server
        .terminal_service
        .write_input(&id, format!("/bin/sh '{}'\n", script.display()).as_bytes())
        .unwrap();
    let text = agent_ready.await;
    let start = text.find("AGENT_PID=").unwrap() + "AGENT_PID=".len();
    let pid: i32 = text[start..]
        .split(';')
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    server
        .agent_states
        .publish_canonical(crate::daemon::agent_state::AgentState {
            session_id: id.clone(),
            state: "working".into(),
            agent: Some("omo".into()),
            provider_session: None,
            detail: None,
            origin: crate::daemon::protocol::AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        });
    // Subscribe to the owner channel before the kill.
    let mut frames = crate::hub_runtime::subscribe_panel_events();
    // The second full process listing proves the first one was classified, so the observer
    // has seen the agent own the foreground before it is killed.
    let (listed_tx, mut listed_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    server.spawn_foreground_observer_with(Arc::new(move || {
        let _ = listed_tx.send(());
        crate::terminal::foreground::capture_process_snapshot()
    }));
    tokio::time::timeout(Duration::from_secs(10), async {
        listed_rx.recv().await.unwrap();
        // The pane is silent while the agent waits: activity asks for the second listing,
        // which the observer takes only after it classified the first.
        server.terminal_service.output_hub().touch_activity(&id);
        listed_rx.recv().await.unwrap();
    })
    .await
    .expect("the observer lists processes twice");
    // SAFETY: the pid is the pane's own agent process, read from its output.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    let wanted = format!(
        "{}:{id}",
        crate::remote::reference_chat::files::reference_host_id()
    );
    let frame = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match frames.recv().await {
                Ok(frame)
                    if frame["type"] == "panel.session"
                        && frame["sessionRef"] == wanted.as_str()
                        && frame["session"]["health"]["type"] == "failed" =>
                {
                    return frame;
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("panel channel closed"),
            }
        }
    })
    .await
    .expect("a failed panel.session frame within 5s of the kill");
    assert_eq!(frame["session"]["health"]["type"], "failed");

    server.terminal_service.write_input(&id, b"exit\n").unwrap();
    server.terminal_service.close_session(&id).await.unwrap();
    drop(directory);
    drop(output);
}

/// Collects the pane's output until `marker` appears; a protocol handshake, not a delay.
async fn output_until(
    output: &mut broadcast::Receiver<crate::terminal::output_hub::OutputChunk>,
    marker: &str,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut seen = Vec::new();
        loop {
            match output.recv().await {
                Ok(chunk) => seen.extend_from_slice(&chunk.bytes),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    panic!("PTY closed before {}", marker)
                }
            }
            if String::from_utf8_lossy(&seen).contains(marker) {
                return;
            }
        }
    })
    .await
    .expect("pane marker");
}

/// A bash pane at its prompt.
async fn pane_at_its_prompt(server: &DaemonServer, root: &Path) -> String {
    let mut command = portable_pty::CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    let (id, _lifecycle) = server
        .terminal_service
        .spawn_resolved_with_id(
            uuid::Uuid::new_v4().to_string(),
            command,
            80,
            24,
            crate::terminal::pty::ResolvedSpawnContext {
                root: root.to_owned(),
                cwd: root.to_owned(),
                managed_workspace_id: None,
            },
        )
        .unwrap();
    let (_history, mut output) = server
        .terminal_service
        .output_hub()
        .observe_for_test(&id)
        .unwrap();
    server
        .terminal_service
        .write_input(&id, b"stty -echo; PS1='SHELL_''READY>'\n")
        .unwrap();
    output_until(&mut output, "SHELL_READY>").await;
    id
}

/// Puts a program that is no agent in front of the pane until it reads a line, as ssh or tmux.
async fn start_other_program(server: &DaemonServer, id: &str) {
    let (_history, mut output) = server
        .terminal_service
        .output_hub()
        .observe_for_test(id)
        .unwrap();
    server
        .terminal_service
        .write_input(id, b"/bin/sh -c 'printf IN_\"\"FRONT; read line; exit 0'\n")
        .unwrap();
    output_until(&mut output, "IN_FRONT").await;
}

/// The previous daemon hands over the conversation of a claude it knew in the pane.
fn hand_over_claude(server: &DaemonServer, id: &str) {
    server.adopt_learned_conversations(vec![crate::daemon::agent_state::LearnedConversation {
        session_id: id.to_owned(),
        agent: Some("claude".into()),
        provider_session: crate::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: "handed-over".into(),
            transcript_path: None,
        },
        released: false,
        reported_state: None,
    }]);
}

/// Waits until a listing shows that the agent left the pane.
async fn listed_released(server: &DaemonServer, id: &str) {
    use crate::remote::state::PaneAgent;

    let mut panes = server.remote_state.pane_agents.subscribe();
    tokio::time::timeout(
        Duration::from_secs(10),
        panes.wait_for(|panes| panes.get(id) == Some(&PaneAgent::Left)),
    )
    .await
    .expect("a listing shows that the agent left")
    .unwrap();
    assert_eq!(server.remote_state.agent_released(id), Some(true));
}

/// Starts the observer and tells of each process listing it takes.
fn observe_listings(server: &Arc<DaemonServer>) -> tokio::sync::mpsc::UnboundedReceiver<()> {
    let (listed_tx, listed_rx) = tokio::sync::mpsc::unbounded_channel();
    server.spawn_foreground_observer_with(Arc::new(move || {
        let _ = listed_tx.send(());
        crate::terminal::foreground::capture_process_snapshot()
    }));
    listed_rx
}

/// Waits until at least two listings that started after this call were classified: one is taken
/// only after the one before it was.
async fn two_more_listings(
    server: &DaemonServer,
    id: &str,
    listed: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
) {
    while listed.try_recv().is_ok() {}
    tokio::time::timeout(Duration::from_secs(30), async {
        for _ in 0..4 {
            server.terminal_service.output_hub().touch_activity(id);
            listed.recv().await.unwrap();
        }
    })
    .await
    .expect("the observer lists processes four times");
}

/// What the pane's entry says of its agent: whether it was released and whether it is present.
async fn listed_agent(server: &DaemonServer, id: &str) -> (Option<bool>, Option<bool>) {
    use crate::agent_control::AgentControlOp;
    use crate::remote::server::agent_control_service::handle;

    let op = AgentControlOp::Read {
        session_id: id.to_owned(),
    };
    let read = handle(&server.remote_state, op).await.unwrap();
    let session = &read["session"];
    (
        session["agentReleased"].as_bool(),
        session["agentPresent"].as_bool(),
    )
}

/// A pane handed over by the previous daemon arrives after the observers were installed: its state
/// must be read all the same, or every client keeps the state it last heard for that pane.
#[tokio::test]
async fn a_handed_over_pane_has_its_state_read_by_this_daemon() {
    let directory = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let server = Arc::new(DaemonServer::new());
    let id = pane_at_its_prompt(&server, directory.path()).await;
    assert!(server.remote_state.agent_events.latest(&id).is_none());
    let mut readings = server.remote_state.agent_events.subscribe();

    server.follow_adopted_panes();
    tokio::time::timeout(Duration::from_secs(10), async {
        while readings.recv().await.unwrap().session_id != id {}
    })
    .await
    .expect("the handed-over pane is read");

    server.terminal_service.close_session(&id).await.unwrap();
}

/// An agent whose conversation the previous daemon handed over left before this daemon listed its
/// pane: the first listing releases it, and it stays released whatever is started there then.
#[tokio::test]
async fn an_agent_that_left_during_a_handover_is_released_whatever_is_started_there() {
    let directory = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let server = Arc::new(DaemonServer::new());
    let id = pane_at_its_prompt(&server, directory.path()).await;
    hand_over_claude(&server, &id);
    assert_eq!(server.remote_state.agent_released(&id), Some(false));
    let mut listed = observe_listings(&server);
    listed_released(&server, &id).await;

    start_other_program(&server, &id).await;
    two_more_listings(&server, &id, &mut listed).await;
    let agent = listed_agent(&server, &id).await;
    assert_eq!(agent, (Some(true), Some(false)));

    server.terminal_service.close_session(&id).await.unwrap();
}

/// An agent inside tmux is no process of the pane's shell, so after a handover this daemon's
/// listings show only the program in front. That is no evidence the agent left, nor that it is
/// there; its shell shows that it left.
#[tokio::test]
async fn an_agent_inside_another_program_survives_a_handover() {
    let directory = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let server = Arc::new(DaemonServer::new());
    let id = pane_at_its_prompt(&server, directory.path()).await;
    start_other_program(&server, &id).await;
    hand_over_claude(&server, &id);

    let mut listed = observe_listings(&server);
    two_more_listings(&server, &id, &mut listed).await;
    assert_eq!(
        server.agent_states.retained_state(&id).unwrap().origin,
        AgentStateOrigin::ProcessObserved
    );
    let agent = listed_agent(&server, &id).await;
    assert_eq!(agent, (Some(false), Some(false)));

    server.terminal_service.write_input(&id, b"\n").unwrap();
    listed_released(&server, &id).await;

    server.terminal_service.close_session(&id).await.unwrap();
}

/// Live E2E `release` (plan rex-learnings-20261030, R12): a program reports `working` over
/// OSC 7501 and exits without the observer ever sampling it as an agent. The shell taking
/// the foreground back must still drop the report instead of pinning the pane to working.
#[tokio::test]
async fn shell_regaining_the_foreground_releases_an_unsampled_reporter() {
    let (directory, script) = ferryx_foundation::blocking::run_blocking(|| {
        let directory = tempfile::tempdir().unwrap();
        // Not an agent name: ProcessTransition can never see this program as an Agent,
        // exactly like a reporter that exits within one observation tick.
        let script = directory.path().join("reporter");
        std::fs::write(
            &script,
            "printf '\\033]7501;state=working:app=e2e\\033\\\\'\nread answer\n",
        )
        .unwrap();
        Ok((directory, script))
    })
    .await
    .unwrap();
    let server = Arc::new(DaemonServer::new());
    let mut command = portable_pty::CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    let (id, _lifecycle) = server
        .terminal_service
        .spawn_resolved_with_id(
            uuid::Uuid::new_v4().to_string(),
            command,
            80,
            24,
            crate::terminal::pty::ResolvedSpawnContext {
                root: directory.path().to_owned(),
                cwd: directory.path().to_owned(),
                managed_workspace_id: None,
            },
        )
        .unwrap();
    let (_history, mut output) = server
        .terminal_service
        .output_hub()
        .observe_for_test(&id)
        .unwrap();
    let mut states = server.agent_states.subscribe(&id);
    // The quotes keep the echoed command line from containing the marker itself.
    server
        .terminal_service
        .write_input(&id, b"stty -echo; PS1='SHELL_''READY>'\n")
        .unwrap();
    output_until(&mut output, "SHELL_READY>").await;
    server
        .terminal_service
        .write_input(&id, format!("/bin/sh '{}'\n", script.display()).as_bytes())
        .unwrap();
    // The report is published while the reporter blocks in `read`, in front of its pane.
    let reported = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let update = states.receiver.recv().await.unwrap();
            if update.state.origin == crate::daemon::protocol::AgentStateOrigin::Protocol {
                return update.state;
            }
        }
    })
    .await
    .expect("protocol report");
    assert_eq!(reported.state, "working");
    server.terminal_service.write_input(&id, b"done\n").unwrap();
    output_until(&mut output, "SHELL_READY>").await;

    server.spawn_foreground_observer();
    let released = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let update = states.receiver.recv().await.unwrap();
            if update.state.state != "working" {
                return update.state;
            }
        }
    })
    .await
    .expect("the shell owning the foreground again must release the report");
    assert_eq!(released.state, "idle");
    // The release hands the pane back to screen inference (finding 2).
    assert!(!released.origin.claims_activity(), "{:?}", released.origin);

    server.terminal_service.write_input(&id, b"exit\n").unwrap();
    server.terminal_service.close_session(&id).await.unwrap();
    drop(directory);
}

/// Plan Todo 14 Part A: isolated real-daemon E2E verifying the full unified status and inbox
/// badge lifecycle across all 6 transitions, episode-bound acknowledgement + journal survival,
/// mid-turn failure retention, and pane removal.
#[test]
fn unified_status_inbox_badge_e2e() {
    // The unoptimized build of this daemon + observer + agent-control future needs more than
    // the 2 MiB a test thread gets by default (measured: it overflows there, passes at 16 MiB),
    // so it runs on its own thread with an explicit stack instead of `#[tokio::test]`.
    std::thread::Builder::new()
        .name("unified_status_inbox_badge_e2e".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(unified_status_inbox_badge_e2e_body())
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn unified_status_inbox_badge_e2e_body() {
    use crate::agent_control::{AgentControlOp, AgentControlState};
    use crate::daemon::agent_observer::{AgentObserverHub, ObserverTiming};
    use crate::daemon::client::DaemonClient;
    use crate::remote::machine_operation_journal::MachineOperationJournal;
    use crate::remote::reference_chat::types::ReferencePromptAnswer;
    use crate::remote::server::agent_control_service::handle;
    use ferryx_hub_proto::supervisor::panel_contract::{AttentionGroup, FleetSession, SessionRef};
    use std::os::unix::fs::PermissionsExt;

    const APPROVAL_SCREEN: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
    ));
    const IDLE_TURN_SCREEN: &str = "❯ list it\n\n⏺ Listed the directory.\n  It has README.md and src.\n\n✻ Baked for 4s · done 4:03 PM\n\n\n────────────────────────────────────────\n❯\n────────────────────────────────────────\n  ⏸ manual mode on · ? for shortcuts · ← for agents\n";

    let (root, data_dir) = ferryx_foundation::blocking::run_blocking(|| {
        let root = tempfile::Builder::new()
            .prefix("fx-sib-e2e")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let data_dir = root.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Ok((root, data_dir))
    })
    .await
    .unwrap();
    let config_path = data_dir.join("config");
    let auth_path = data_dir.join("auth");

    let server = Arc::new(DaemonServer::new_with_paths(
        Some(config_path.clone()),
        Some(auth_path.clone()),
    ));
    // Controlled observer timing: quiet > 3s (3.2s) and heartbeat renewal shortly after (4.0s)
    // so silent-working persistence and lease renewal are verified without flaky sleeps.
    let observer_hub = Arc::new(AgentObserverHub::with_timing(
        server.terminal_service.inner_arc(),
        Arc::clone(&server.remote_state.agent_events),
        ObserverTiming {
            debounce: Duration::from_millis(50),
            quiet: Duration::from_millis(3_200),
            heartbeat: Duration::from_millis(4_000),
        },
    ));
    observer_hub.attach(
        server.session_service.agent_state_hub(),
        Arc::clone(&server.session_service.workspace_service.machine_events),
    );
    server
        .session_service
        .install_agent_watch(Arc::clone(&observer_hub));

    let repo = ferryx_foundation::blocking::run_blocking(|| Ok(super::tests::init_test_git_repo()))
        .await
        .unwrap();
    let workspace_id = format!("sib-e2e-{}", uuid::Uuid::new_v4());
    server
        .handle_register_workspace(&workspace_id, repo.path().to_str().unwrap())
        .unwrap();

    let socket = root.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let serving = Arc::clone(&server);
    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let serving = Arc::clone(&serving);
            tokio::spawn(async move { serving.handle_client(stream).await });
        }
    });
    let client = DaemonClient::new_with_socket(socket);

    // Subscribe to the real daemon panel stream BEFORE spawning any PTY or triggering transitions.
    let mut panel_events = client.subscribe_remote_events().await.unwrap();

    let driver_script = root.path().join("driver.sh");
    let omo_script = root.path().join("omo");
    {
        let driver_path = driver_script.clone();
        let omo_path = omo_script.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            let script = format!(
                concat!(
                    "printf '\\033]2;⠋ Claude Code\\007\\033[2J\\033[HWorking on task...\\r\\n'\n",
                    "read step1_done\n",
                    "printf '\\033]2;Claude Code\\007\\033[2J\\033[H'\n",
                    "cat <<'__FERRYX_APPROVAL__'\n{approval}\n__FERRYX_APPROVAL__\n",
                    "read answer\n",
                    "printf '\\033]2;✳ Claude Code\\007\\033[2J\\033[H'\n",
                    "cat <<'__FERRYX_TURN__'\n{turn}\n__FERRYX_TURN__\n",
                    "read step4_done\n",
                ),
                approval = APPROVAL_SCREEN.trim_end(),
                turn = IDLE_TURN_SCREEN.trim_end(),
            );
            std::fs::write(&driver_path, script).unwrap();
            std::fs::write(&omo_path, "printf 'AGENT_PID=%s;PIDEND' $$\nread answer\n").unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    // 1. Spawn a real PTY session in the temp worktree -> emit OSC title + working output.
    let spawn_resp = client
        .send_request(DaemonRequest::Spawn {
            client_request_id: format!("spawn-{}", uuid::Uuid::new_v4()),
            workspace_id,
            worktree: None,
            cwd: None,
            cols: 100,
            rows: 30,
            shell: Some("/bin/sh".to_string()),
            startup: None,
            local_split: None,
            session_id: None,
        })
        .await
        .unwrap();
    let id = match spawn_resp {
        DaemonResponse::SpawnOk { session_id, .. } => session_id,
        other => panic!("expected SpawnOk, got {other:?}"),
    };
    let host_id = crate::remote::reference_chat::files::reference_host_id();
    let wanted_ref = SessionRef::new(&host_id, &id).to_string();

    let (_history, mut pty_output) = server
        .terminal_service
        .output_hub()
        .observe_for_test(&id)
        .unwrap();
    server
        .terminal_service
        .write_input(&id, b"stty -echo; PS1='SHELL_''READY>'\n")
        .unwrap();
    output_until(&mut pty_output, "SHELL_READY>").await;

    async fn next_panel_frame(
        rx: &mut tokio::sync::mpsc::Receiver<DaemonRemoteEvent>,
        target_ref: &str,
    ) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let event = rx
                    .recv()
                    .await
                    .expect("panel event stream closed unexpectedly");
                if event.event == SUPERVISOR_PANEL_EVENT
                    && event.payload["sessionRef"] == target_ref
                {
                    return event.payload;
                }
            }
        })
        .await
        .expect("timed out waiting for supervisor_panel_event")
    }

    let now_before_work = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    server
        .terminal_service
        .write_input(
            &id,
            format!("/bin/sh '{}'\n", driver_script.display()).as_bytes(),
        )
        .unwrap();

    let working_payload = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let payload = next_panel_frame(&mut panel_events, &wanted_ref).await;
            if payload["type"] == "panel.session"
                && payload["session"]["state"] == "working"
                && payload["session"]["attention"]["group"] == "working"
            {
                return payload;
            }
        }
    })
    .await
    .expect("timed out waiting for working panel.session");
    let working_fleet: FleetSession =
        serde_json::from_value(working_payload["session"].clone()).unwrap();
    assert_eq!(
        working_fleet.attention.as_ref().map(|a| a.group),
        Some(AttentionGroup::Working)
    );
    let lease1 = working_fleet
        .lease_expires_at_ms
        .expect("working session must carry leaseExpiresAtMs");
    assert!(
        lease1 > now_before_work,
        "leaseExpiresAtMs ({lease1}) should exceed now ({now_before_work})"
    );

    // 2. Hold output silent for >3s while title/process remains working: must NOT drop at 3s,
    //    and heartbeat must renew leaseExpiresAtMs.
    let silent_since = tokio::time::Instant::now();
    let renewed_payload = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let payload = next_panel_frame(&mut panel_events, &wanted_ref).await;
            assert_eq!(
                payload["type"], "panel.session",
                "unexpected frame: {payload}"
            );
            assert_eq!(
                payload["session"]["state"], "working",
                "working must remain active across >3s silence: {payload}"
            );
            assert_eq!(
                payload["session"]["attention"]["group"], "working",
                "group must remain Working across >3s silence: {payload}"
            );
            let lease = payload["session"]["leaseExpiresAtMs"]
                .as_i64()
                .expect("renewed leaseExpiresAtMs");
            if lease >= lease1 + 3_500 {
                return payload;
            }
        }
    })
    .await
    .expect("timed out waiting for heartbeat lease renewal after >3s silence");
    assert!(
        silent_since.elapsed() >= Duration::from_secs(3),
        "silence hold must span >3s, elapsed {:?}",
        silent_since.elapsed()
    );
    let lease2 = renewed_payload["session"]["leaseExpiresAtMs"]
        .as_i64()
        .unwrap();
    assert!(
        lease2 > lease1,
        "heartbeat must renew leaseExpiresAtMs ({lease2} > {lease1})"
    );

    // 3. Emit pending prompt (Blocked) -> assert panel.session emits needsYou with promptId.
    server.terminal_service.write_input(&id, b"\n").unwrap();
    let blocked_payload = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let payload = next_panel_frame(&mut panel_events, &wanted_ref).await;
            if payload["type"] == "panel.session"
                && payload["session"]["state"] == "blocked"
                && payload["session"]["attention"]["group"] == "needsYou"
            {
                return payload;
            }
        }
    })
    .await
    .expect("timed out waiting for blocked needsYou panel.session");
    let blocked_fleet: FleetSession =
        serde_json::from_value(blocked_payload["session"].clone()).unwrap();
    assert_eq!(
        blocked_fleet.attention.as_ref().map(|a| a.group),
        Some(AttentionGroup::NeedsYou)
    );
    let pending = blocked_fleet
        .pending_prompt
        .as_ref()
        .expect("blocked panel.session must include pendingPrompt");
    let prompt_id = pending.prompt_id.clone();
    let screen_revision = pending
        .screen_revision
        .clone()
        .expect("pendingPrompt must carry screenRevision");
    assert!(!prompt_id.is_empty());

    // 4. Resolve prompt -> finish (Idle) -> assert panel.session emits unread with completedAtMs + episodeId.
    let answer_res = handle(
        &server.remote_state,
        AgentControlOp::Answer {
            session_id: id.clone(),
            prompt_id,
            screen_revision,
            answer: ReferencePromptAnswer {
                option_index: Some(0),
                ..Default::default()
            },
            request_id: None,
        },
    )
    .await
    .expect("answering pending prompt should succeed");
    assert_eq!(answer_res["receipt"]["stage"], "accepted", "{answer_res}");

    let unread_payload = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let payload = next_panel_frame(&mut panel_events, &wanted_ref).await;
            if payload["type"] == "panel.session"
                && payload["session"]["state"] == "idle"
                && payload["session"]["attention"]["group"] == "unread"
            {
                return payload;
            }
        }
    })
    .await
    .expect("timed out waiting for unread panel.session");
    let unread_fleet: FleetSession =
        serde_json::from_value(unread_payload["session"].clone()).unwrap();
    assert_eq!(
        unread_fleet.attention.as_ref().map(|a| a.group),
        Some(AttentionGroup::Unread)
    );
    assert_eq!(
        server
            .remote_state
            .agent_events
            .latest(&id)
            .map(|obs| obs.state),
        Some(AgentControlState::Idle)
    );
    let completed_at_ms = unread_fleet
        .completed_at_ms
        .expect("unread session must have completedAtMs");
    let episode_id = unread_fleet
        .episode_id
        .clone()
        .expect("unread session must have episodeId");

    // 5. AcknowledgeAgentOutcome: stale-episode rejection first, then matching episode -> seen,
    //    plus durable survival in machine_operation_journal / restart stamp seeding.
    let stale_ack = client
        .send_request(DaemonRequest::AcknowledgeAgentOutcome {
            session_id: id.clone(),
            expected_episode: Some("done:stale-mismatch".to_string()),
        })
        .await
        .unwrap();
    assert!(matches!(
        stale_ack,
        DaemonResponse::AcknowledgeAgentOutcomeOk
    ));
    assert!(
        !server.remote_state.agent_events.read_state(&id),
        "stale expected_episode must not mark unread episode as read"
    );
    assert_eq!(server.remote_state.agent_events.last_seen_at_ms(&id), None);
    let read_after_stale = handle(
        &server.remote_state,
        AgentControlOp::Read {
            session_id: id.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        read_after_stale["session"]["attention"]["group"], "unread",
        "unread must not be cleared on stale episode ack: {read_after_stale}"
    );

    let matching_ack = client
        .send_request(DaemonRequest::AcknowledgeAgentOutcome {
            session_id: id.clone(),
            expected_episode: Some(episode_id.clone()),
        })
        .await
        .unwrap();
    assert!(matches!(
        matching_ack,
        DaemonResponse::AcknowledgeAgentOutcomeOk
    ));

    let seen_payload = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let payload = next_panel_frame(&mut panel_events, &wanted_ref).await;
            if payload["type"] == "panel.session"
                && payload["session"]["attention"]["group"] == "seen"
            {
                return payload;
            }
        }
    })
    .await
    .expect("timed out waiting for seen panel.session after matching ack");
    let seen_fleet: FleetSession = serde_json::from_value(seen_payload["session"].clone()).unwrap();
    assert_eq!(
        seen_fleet.attention.as_ref().map(|a| a.group),
        Some(AttentionGroup::Seen)
    );
    let last_seen_at_ms = seen_fleet
        .last_seen_at_ms
        .expect("seen session must carry lastSeenAtMs");
    assert!(
        last_seen_at_ms >= completed_at_ms,
        "lastSeenAtMs ({last_seen_at_ms}) must be >= completedAtMs ({completed_at_ms})"
    );
    assert_eq!(seen_fleet.completed_at_ms, Some(completed_at_ms));
    assert_eq!(seen_fleet.episode_id.as_deref(), Some(episode_id.as_str()));

    // Flush stamp writer and verify durable survival in MachineOperationJournal + restarted seed.
    server.remote_state.finish_agent_stamp_writer();
    let journal = MachineOperationJournal::open(data_dir.join("machine-operations.v1.json"));
    let persisted_stamps = journal.agent_stamps().unwrap();
    let session_stamps = persisted_stamps
        .get(&id)
        .expect("acknowledged session stamps must be persisted in machine_operation_journal");
    assert_eq!(session_stamps.last_seen_at_ms, Some(last_seen_at_ms));
    assert_eq!(session_stamps.completed_at_ms, Some(completed_at_ms));
    assert!(
        session_stamps
            .read
            .as_ref()
            .is_some_and(|mark| mark.read && mark.episode.as_deref() == Some(episode_id.as_str())),
        "persisted read mark must retain episode and read=true: {session_stamps:?}"
    );

    let restarted = Arc::new(DaemonServer::new_with_paths(
        Some(config_path),
        Some(auth_path),
    ));
    assert!(
        restarted.remote_state.agent_events.read_state(&id),
        "restarted daemon must preserve read_state from seeded stamps"
    );
    assert_eq!(
        restarted.remote_state.agent_events.last_seen_at_ms(&id),
        Some(last_seen_at_ms)
    );
    assert_eq!(
        restarted.remote_state.agent_events.completed_at_ms(&id),
        Some(completed_at_ms)
    );
    assert_eq!(
        restarted
            .remote_state
            .agent_events
            .episode_id(&id)
            .as_deref(),
        Some(episode_id.as_str())
    );
    restarted.remote_state.finish_agent_stamp_writer();
    drop(restarted);

    // 6. Trigger mid-turn agent death / error outcome inside open PTY -> stays failed/needsYou
    //    until pane close -> close pane -> panel.sessionRemoved + snapshot() excludes session.
    server.terminal_service.write_input(&id, b"\n").unwrap();
    output_until(&mut pty_output, "SHELL_READY>").await;

    server
        .terminal_service
        .write_input(
            &id,
            format!("/bin/sh '{}'\n", omo_script.display()).as_bytes(),
        )
        .unwrap();
    let pid_text = tokio::time::timeout(Duration::from_secs(10), async {
        let mut text = String::new();
        loop {
            match pty_output.recv().await {
                Ok(chunk) => text.push_str(&String::from_utf8_lossy(&chunk.bytes)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("PTY closed before PIDEND"),
            }
            if text.contains("PIDEND") {
                return text;
            }
        }
    })
    .await
    .expect("timed out waiting for omo agent PIDEND");
    let pid_start = pid_text.find("AGENT_PID=").unwrap() + "AGENT_PID=".len();
    let agent_pid: i32 = pid_text[pid_start..]
        .split(';')
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    server.agent_states.publish_canonical(AgentState {
        session_id: id.clone(),
        state: "working".into(),
        agent: Some("omo".into()),
        provider_session: None,
        detail: None,
        origin: AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });

    let (listed_tx, mut listed_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    server.spawn_foreground_observer_with(Arc::new(move || {
        let _ = listed_tx.send(());
        crate::terminal::foreground::capture_process_snapshot()
    }));
    tokio::time::timeout(Duration::from_secs(10), async {
        listed_rx.recv().await.unwrap();
        // The pane is silent while the agent waits: activity asks for the second listing,
        // which the observer takes only after it classified the first.
        server.terminal_service.output_hub().touch_activity(&id);
        listed_rx.recv().await.unwrap();
    })
    .await
    .expect("foreground observer must sample agent process twice");

    // SAFETY: `agent_pid` is the child script spawned inside our own test PTY.
    assert_eq!(unsafe { libc::kill(agent_pid, libc::SIGKILL) }, 0);

    let failed_payload = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let payload = next_panel_frame(&mut panel_events, &wanted_ref).await;
            if payload["type"] == "panel.session"
                && payload["session"]["health"]["type"] == "failed"
                && payload["session"]["attention"]["group"] == "needsYou"
                && payload["session"]["outcome"] == "error"
            {
                return payload;
            }
        }
    })
    .await
    .expect("timed out waiting for failed needsYou panel.session");
    let failed_fleet: FleetSession =
        serde_json::from_value(failed_payload["session"].clone()).unwrap();
    assert_eq!(
        failed_fleet.attention.as_ref().map(|a| a.group),
        Some(AttentionGroup::NeedsYou)
    );
    assert_eq!(failed_fleet.outcome.as_deref(), Some("error"));

    // Verify failed state stays visible while the PTY remains open.
    assert!(server.terminal_service.get_session(&id).is_some());
    let read_failed = handle(
        &server.remote_state,
        AgentControlOp::Read {
            session_id: id.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(read_failed["session"]["health"]["type"], "failed");
    assert_eq!(read_failed["session"]["attention"]["group"], "needsYou");
    assert_eq!(read_failed["session"]["outcome"], "error");
    assert!(
        server
            .remote_state
            .agent_events
            .snapshot()
            .iter()
            .any(|obs| obs.session_id == id),
        "snapshot must still contain session before pane close"
    );

    // Close pane -> panel.sessionRemoved emitted and AgentEventBus::snapshot() excludes session.
    let close_resp = client
        .send_request(DaemonRequest::Close {
            session_id: id.clone(),
            purpose: Default::default(),
            remove_panes: false,
        })
        .await
        .unwrap();
    assert!(matches!(close_resp, DaemonResponse::CloseOk));

    let removed_payload = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let payload = next_panel_frame(&mut panel_events, &wanted_ref).await;
            if payload["type"] == "panel.sessionRemoved" {
                return payload;
            }
        }
    })
    .await
    .expect("timed out waiting for panel.sessionRemoved");
    assert_eq!(removed_payload["sessionRef"], wanted_ref.as_str());
    assert!(
        !server
            .remote_state
            .agent_events
            .snapshot()
            .iter()
            .any(|obs| obs.session_id == id),
        "AgentEventBus::snapshot() must exclude the closed session"
    );

    accept_task.abort();
    let _ = accept_task.await;
    drop(pty_output);
    ferryx_foundation::blocking::run_blocking(move || {
        drop(repo);
        drop(root);
        Ok(())
    })
    .await
    .unwrap();
}
