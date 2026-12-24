use super::*;

#[test]
fn transport_token_matches_only_the_exact_credential() {
    let token = "9Zq3r8Tf2kLp";
    assert!(transport_token_matches(token, Some(token)));
    assert!(!transport_token_matches(token, None));
    assert!(!transport_token_matches(token, Some("")));
    assert!(!transport_token_matches(token, Some("9Zq3r8Tf2kL")));
    assert!(!transport_token_matches(token, Some("9Zq3r8Tf2kLq")));
    assert!(!transport_token_matches(token, Some("9Zq3r8Tf2kLx")));
}

#[test]
fn transport_token_is_read_from_the_request_line() {
    assert_eq!(
        transport_token_from_line(r#"{"type":"handshake","version":5,"token":"abc"}"#)
            .as_deref(),
        Some("abc")
    );
    assert_eq!(
        transport_token_from_line(
            r#"{"type":"agentState","sessionId":"s","state":"idle","token":"abc"}"#
        )
        .as_deref(),
        Some("abc")
    );
    assert_eq!(
        transport_token_from_line(r#"{"type":"handshake","version":5}"#),
        None
    );
    assert_eq!(
        transport_token_from_line(r#"{"type":"handshake","token":42}"#),
        None
    );
    assert_eq!(transport_token_from_line("not json"), None);
}

/// A worker report parses on both ingresses: bare on the unix socket, and on the loopback
/// TCP ingress (Windows) with the boot token beside it, which was refused before.
#[test]
fn a_supervisor_report_line_parses_with_or_without_the_transport_token() {
    let report = Some((
        "s-1".to_string(),
        "e-1".to_string(),
        "# Report\nlast line".to_string(),
    ));
    assert_eq!(
        supervisor_report_line(
            r##"{"type":"supervisorReport","sessionId":"s-1","eventId":"e-1","body":"# Report\nlast line"}"##
        ),
        report
    );
    let with_token = r##"{"type":"supervisorReport","sessionId":"s-1","eventId":"e-1","body":"# Report\nlast line","token":"abc"}"##;
    assert_eq!(supervisor_report_line(with_token), report);
    assert_eq!(
        transport_token_from_line(with_token).as_deref(),
        Some("abc")
    );
    assert_eq!(
        supervisor_report_line(
            r#"{"type":"agentState","sessionId":"s-1","eventId":"e-1","body":"b"}"#
        ),
        None
    );
    assert_eq!(
        supervisor_report_line(
            r#"{"type":"supervisorReport","sessionId":"s-1","eventId":"e-1","body":"b","extra":1}"#
        ),
        None
    );
    assert_eq!(
        supervisor_report_line(
            r#"{"type":"agentState","sessionId":"s","state":"idle","token":"abc"}"#
        ),
        None
    );
}

/// The envelope crush's `internal/herdr` client sends, as measured on omarchy.
fn crush_report(state: &str, agent_session_id: &str) -> String {
    format!(
        r#"{{"id":"crush:report:1761000000000000000","method":"pane.report_agent","params":{{"pane_id":"pane-7","source":"crush","agent":"crush","state":"{state}","seq":3,"agent_session_id":"{agent_session_id}"}}}}"#
    )
}

#[test]
fn crush_herdr_reports_translate_every_measured_state() {
    let session = "3df112d9-e56f-4f69-b8bb-c58b5d580e89";
    for state in ["idle", "working", "blocked"] {
        let (session_id, parsed_state, agent, provider, detail) =
            DaemonServer::parse_herdr_report(&crush_report(state, session))
                .unwrap_or_else(|| panic!("crush {state} report must be accepted"));
        assert_eq!(session_id, "pane-7", "pane_id is the Ferryx session id");
        assert_eq!(parsed_state, state);
        assert_eq!(agent.as_deref(), Some("crush"));
        let provider = provider.expect("agent_session_id becomes the provider session");
        assert_eq!(provider.key, AgentProviderSessionKey::SessionId);
        assert_eq!(provider.id, session);
        assert_eq!(provider.transcript_path, None);
        assert_eq!(detail, None);
    }
    // The first report crush sends, before any prompt, has an empty session id.
    let (_, state, _, provider, _) =
        DaemonServer::parse_herdr_report(&crush_report("idle", "")).expect("init report");
    assert_eq!(state, "idle");
    assert_eq!(
        provider, None,
        "an empty agent_session_id is not a provider session"
    );
}

#[test]
fn herdr_lines_outside_the_crush_report_are_not_translated() {
    let release = r#"{"id":"crush:release:1","method":"pane.release_agent","params":{"pane_id":"pane-7","source":"crush","agent":"crush"}}"#;
    assert_eq!(DaemonServer::parse_herdr_report(release), None);
    assert!(
        herdr_response_line(release).is_some(),
        "release is still answered so crush does not wait out its timeout"
    );
    let unknown_agent =
        crush_report("working", "s").replace(r#""agent":"crush""#, r#""agent":"other""#);
    assert_eq!(DaemonServer::parse_herdr_report(&unknown_agent), None);
    assert_eq!(
        DaemonServer::parse_herdr_report(&crush_report("bogus", "s")),
        None
    );
    assert_eq!(
        DaemonServer::parse_herdr_report(&crush_report("idle", "s").replace("pane-7", "")),
        None
    );
    // Ferryx's own report is neither a herdr request nor answered.
    let own = r#"{"type":"agentState","sessionId":"s1","state":"idle"}"#;
    assert_eq!(DaemonServer::parse_herdr_report(own), None);
    assert_eq!(herdr_response_line(own), None);
}

#[test]
fn a_herdr_request_is_answered_with_one_json_line_echoing_its_id() {
    let response = herdr_response_line(&crush_report("working", "s")).expect("reply");
    assert!(response.ends_with('\n') && response.matches('\n').count() == 1);
    let value: serde_json::Value = serde_json::from_str(response.trim()).expect("json");
    assert_eq!(value["id"], "crush:report:1761000000000000000");
}

#[test]
fn the_port_is_published_only_after_the_token_that_authenticates_it() {
    let dir = tempfile::tempdir().unwrap();
    let port_path = dir.path().join("daemon.port");
    let token_path = dir.path().join("daemon.token");
    // The pair a previous boot left on disk, as a reader finds it mid-restart.
    std::fs::write(&port_path, "41111").unwrap();
    std::fs::write(&token_path, "previous-boot-token").unwrap();

    // Observed between the two writes: a new port visible here would mean a reader can pair a
    // new port with the token the previous boot published beside the old one.
    let observed = std::cell::RefCell::new(None);
    publish_transport_rendezvous_internal(
        &port_path,
        &token_path,
        52222,
        "this-boot-token",
        || {
            *observed.borrow_mut() = Some((
                std::fs::read_to_string(&port_path).unwrap(),
                std::fs::read_to_string(&token_path).unwrap(),
            ));
        },
    )
    .unwrap();

    let (port_between_writes, token_between_writes) = observed.into_inner().unwrap();
    assert_eq!(
        port_between_writes, "41111",
        "the port must still be the predecessor's when this boot's token becomes readable, \
             otherwise a reader finds a port whose credential is not yet on disk"
    );
    assert_eq!(token_between_writes, "this-boot-token");
    assert_eq!(
        std::fs::read_to_string(&token_path).unwrap(),
        "this-boot-token"
    );
    assert_eq!(std::fs::read_to_string(&port_path).unwrap(), "52222");
}

#[test]
fn agent_state_endpoint_is_absent_until_the_ingress_binds() {
    let server = DaemonServer::new_with_paths(None, None);
    assert_eq!(server.agent_state_endpoint(), None);
}

#[test]
fn a_failed_rendezvous_publish_leaves_no_endpoint_to_report() {
    let runtime_dir = std::env::temp_dir().join(format!(
        "ferryx-endpoint-unpublished-{}",
        std::process::id()
    ));
    fs::remove_dir_all(&runtime_dir).ok();

    // An absent runtime directory is the publish failure the ingress reports as unavailable.
    // The endpoint must stay absent, or a caller observes an unavailable ingress beside an
    // endpoint that no pane can discover.
    let endpoint = Mutex::new(None);
    assert!(
        publish_agent_state_endpoint(&endpoint, &runtime_dir, 41_234, "token-abc").is_err(),
        "publishing into an absent runtime directory must fail"
    );
    assert_eq!(
        *endpoint.lock(),
        None,
        "an unpublished rendezvous must never be reported as an endpoint"
    );
    assert!(!runtime_dir.exists());

    // The endpoint becomes observable only with the record it names, and it names the pair
    // that record carries.
    fs::create_dir_all(&runtime_dir).expect("create runtime dir");
    publish_agent_state_endpoint(&endpoint, &runtime_dir, 41_234, "token-abc")
        .expect("publish endpoint");
    assert_eq!(*endpoint.lock(), Some((41_234, "token-abc".to_string())));
    assert_eq!(
        fs::read_to_string(runtime_dir.join(AGENT_STATE_RENDEZVOUS_FILE))
            .expect("read published record"),
        "41234\ntoken-abc\n"
    );

    fs::remove_dir_all(&runtime_dir).ok();
}

#[test]
fn readiness_is_released_only_after_the_ingress_failure_is_recorded() {
    let server = DaemonServer::new_with_paths(None, None);
    let (ready_tx, mut ready_rx) = tokio::sync::oneshot::channel();
    // Read from inside the readiness signal itself, so the assertion is on the ordering and
    // not on the final state: a boot that signals first and records afterwards observes
    // `false` here and fails.
    let recorded_before_signal = std::cell::Cell::new(None);
    let probe = &server;
    probe.settle_agent_state_ingress(None, || {
        recorded_before_signal.set(Some(probe.agent_state_ingress_unavailable()));
        let _ = ready_tx.send(());
    });
    assert_eq!(
        recorded_before_signal.get(),
        Some(true),
        "the failed ingress must be recorded before readiness is released"
    );
    assert!(
        server.agent_state_ingress_unavailable(),
        "a boot without a usable ingress must record it rather than leave callers to infer it"
    );
    assert!(
        ready_rx.try_recv().is_ok(),
        "readiness must still be signalled: terminals keep working without the ingress"
    );
}

#[tokio::test]
async fn a_bound_ingress_is_not_recorded_as_unavailable() {
    let server = DaemonServer::new_with_paths(None, None);
    let (ready_tx, mut ready_rx) = tokio::sync::oneshot::channel();
    // A live handle stands in for an ingress that bound and published its endpoint.
    let ingress = Some(tokio::spawn(async {}));
    let probe = &server;
    probe.settle_agent_state_ingress(ingress, || {
        let _ = ready_tx.send(());
    });
    assert!(
        !server.agent_state_ingress_unavailable(),
        "an ingress that bound must never be reported as a failure"
    );
    assert!(
        ready_rx.try_recv().is_ok(),
        "readiness must still be signalled when the ingress bound"
    );
}

#[test]
fn agent_state_rendezvous_record_sits_beside_the_socket() {
    // The non-unix ingress publishes its loopback port and bearer token to this one record,
    // and `apply_agent_state_tcp_env` reads exactly it before a pane spawns.
    let socket = get_agent_state_socket_path();
    let runtime_dir = socket.parent().expect("agent state socket has a parent");
    assert_eq!(
        get_agent_state_rendezvous_path(),
        runtime_dir.join(AGENT_STATE_RENDEZVOUS_FILE)
    );
}

#[test]
fn rendezvous_publish_writes_the_port_and_the_token_as_one_file() {
    let runtime_dir =
        std::env::temp_dir().join(format!("ferryx-rendezvous-{}", std::process::id()));
    fs::create_dir_all(&runtime_dir).expect("create rendezvous dir");
    clear_stale_agent_state_rendezvous(&runtime_dir);

    publish_agent_state_rendezvous(&runtime_dir, 41_234, "token-abc")
        .expect("publish rendezvous");
    let record = runtime_dir.join(AGENT_STATE_RENDEZVOUS_FILE);
    assert_eq!(
        fs::read_to_string(&record).expect("read published rendezvous"),
        "41234\ntoken-abc\n",
        "one record must carry both the port and the token"
    );
    // The pair exists under a single name, and the staged file the rename consumed is gone.
    assert!(!runtime_dir.join("agent-state.port").exists());
    assert!(!runtime_dir.join("agent-state.token").exists());
    assert!(!runtime_dir
        .join(format!("{AGENT_STATE_RENDEZVOUS_FILE}.tmp"))
        .exists());

    // A later boot replaces the record in place rather than leaving two halves behind.
    publish_agent_state_rendezvous(&runtime_dir, 41_235, "token-def")
        .expect("republish rendezvous");
    assert_eq!(
        fs::read_to_string(&record).expect("read republished rendezvous"),
        "41235\ntoken-def\n"
    );

    // Clearing drops the record and the two-file pair older builds published.
    fs::write(runtime_dir.join("agent-state.port"), "41234").expect("stage legacy port");
    fs::write(runtime_dir.join("agent-state.token"), "token-abc").expect("stage legacy token");
    clear_stale_agent_state_rendezvous(&runtime_dir);
    assert!(!record.exists());
    assert!(!runtime_dir.join("agent-state.port").exists());
    assert!(!runtime_dir.join("agent-state.token").exists());

    fs::remove_dir_all(&runtime_dir).ok();
}
