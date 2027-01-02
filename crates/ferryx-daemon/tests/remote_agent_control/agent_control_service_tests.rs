use super::*;
#[cfg(feature = "hub")]
mod durable_tests {
    use super::*;
    include!("agent_control_service_durable_tests.rs");
}
include!("agent_control_service_order_tests.rs");
use crate::remote::backend::RemoteSessionBackend as _;
use crate::remote::reference_chat::types::ReferencePromptAnswer;

#[test]
fn a_multi_select_card_has_no_desktop_view_and_a_single_choice_card_does() {
    let multi = reference_prompts::detect_reference_prompt(
            "claude",
            include_str!("../../../ferryx-remote-chat/src/fixtures/claude/prompt/question-tabs-multiselect.screen"),
        )
        .expect("the multi-select fixture is a card");
    assert!(multi.multi_select);
    assert!(prompt_view(&multi, "rev".into()).is_none());

    let single = reference_prompts::detect_reference_prompt(
        "claude",
        include_str!("../../../ferryx-remote-chat/src/fixtures/claude/prompt/question.screen"),
    )
    .expect("the question fixture is a card");
    assert!(!single.multi_select);
    assert!(prompt_view(&single, "rev".into()).is_some());
}
#[test]
fn a_session_ref_names_this_computer_or_the_paired_host_that_owns_the_pane() {
    assert_eq!(
        agent_target("local:pane-1", "studio").unwrap(),
        (None, "pane-1".into())
    );
    assert_eq!(
        agent_target("studio:pane-1", "studio").unwrap(),
        (None, "pane-1".into()),
        "this machine's configured host id names it too"
    );
    assert_eq!(
        agent_target("omarchy:pane:1", "studio").unwrap(),
        (Some("omarchy".into()), "pane:1".into()),
        "another computer's pane is forwarded to that computer, never typed into a local pane"
    );
    for bad in ["nohost", ":pane-1", "studio:", ""] {
        assert_eq!(
            agent_target(bad, "studio").unwrap_err().code,
            ScopeErrorCode::InvalidRequest,
            "{bad}"
        );
    }
}

#[test]
fn a_decision_tap_is_exactly_one_option_with_the_stale_guard() {
    let body: DecisionAnswerBody = serde_json::from_value(serde_json::json!({
        "promptId": "p1", "screenRevision": "rev-3", "optionIndex": 1
    }))
    .unwrap();
    let AgentControlOp::Answer {
        session_id,
        prompt_id,
        screen_revision,
        answer,
        request_id,
    } = decision_answer_op("pane-1".into(), body)
    else {
        panic!("a decision tap is an answer");
    };
    assert_eq!(
        (
            session_id.as_str(),
            prompt_id.as_str(),
            screen_revision.as_str()
        ),
        ("pane-1", "p1", "rev-3")
    );
    assert_eq!(answer.option_index, Some(1));
    assert!(answer.is_single_choice());
    assert_eq!(request_id, None);
    for bad in [
        serde_json::json!({"promptId": "p", "optionIndex": 0}),
        serde_json::json!({"promptId": "p", "screenRevision": "r"}),
        serde_json::json!({"promptId": "p", "screenRevision": "r", "optionIndex": 0, "customText": "x"}),
        serde_json::json!({"promptId": "p", "screenRevision": "r", "customText": "  "}),
        serde_json::json!({"promptId": "p", "screenRevision": "r", "optionIndex": 0, "extra": 1}),
    ] {
        assert!(
            serde_json::from_value::<DecisionAnswerBody>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_decision_reply_is_the_owner_s_text_through_the_same_answer() {
    let body: DecisionAnswerBody = serde_json::from_value(serde_json::json!({
        "promptId": "p1", "screenRevision": "rev-3", "customText": "use the staging bucket",
        "requestId": "r-1"
    }))
    .unwrap();
    let AgentControlOp::Answer {
        screen_revision,
        answer,
        request_id,
        ..
    } = decision_answer_op("pane-1".into(), body)
    else {
        panic!("a decision reply is an answer");
    };
    assert_eq!(screen_revision, "rev-3");
    assert_eq!(
        answer.custom_text.as_deref(),
        Some("use the staging bucket")
    );
    assert_eq!(answer.option_index, None);
    assert!(answer.is_single_choice());
    assert_eq!(request_id.as_deref(), Some("r-1"));
}

#[test]
fn a_forward_failure_never_reaches_the_phone_as_its_own_401_and_unknown_is_outcome_unknown() {
    for code in [
        "UNAUTHORIZED",
        "FORBIDDEN",
        "MACHINE_ACCESS_REQUIRED",
        "REPAIR_REQUIRED",
        "HOST_UNAVAILABLE",
    ] {
        assert_eq!(
            forward_scope_code(code),
            ScopeErrorCode::InventoryIncomplete,
            "{code}"
        );
    }
    assert_eq!(
        forward_scope_code("REQUEST_CONFLICT"),
        ScopeErrorCode::RequestConflict
    );
    assert_eq!(
        forward_scope_code("PROVIDER_OWNED"),
        ScopeErrorCode::ProviderOwned
    );
    assert_eq!(forward_scope_code("NOT_FOUND"), ScopeErrorCode::NotFound);
    assert_eq!(
        forward_scope_code("OPERATION_OUTCOME_UNKNOWN"),
        ScopeErrorCode::OperationOutcomeUnknown
    );
    assert_eq!(
        forward_scope_code("PAIRED_HOST_INVALID_RESPONSE"),
        ScopeErrorCode::OperationOutcomeUnknown
    );
}

#[tokio::test]
async fn a_forward_is_re_authorized_audited_once_under_the_device_and_mints_an_id_even_when_refused(
) {
    let (_backend, state) = pane("agent-control-forward-auth", CLAUDE_APPROVAL);
    let refuse: AsyncAuthorizer = Arc::new(|| -> Result<(), ScopeError> {
        Err(reference_chat_scope(
            ScopeErrorCode::Unauthorized,
            "the caller's device is no longer authorized",
        ))
    });
    let before = state.agent_control_audit.recent().len();

    let error = forward_as(
        &state,
        "omarchy".into(),
        AgentControlOp::Stop {
            session_id: "pane-9".into(),
            request_id: None,
        },
        "device-1",
        refuse,
        None,
    )
    .await
    .expect_err("the second authorization check refuses");

    assert_eq!(error.code, ScopeErrorCode::Unauthorized);
    let audit = state.agent_control_audit.recent();
    assert_eq!(audit.len(), before + 1, "exactly one audit line: {audit:?}");
    let line = audit.last().unwrap();
    assert_eq!(
        (
            line.device_id.as_str(),
            line.op.as_str(),
            line.code.as_str()
        ),
        ("device-1", "stop", "UNAUTHORIZED")
    );
    assert!(
        line.request_id.is_some(),
        "a stop with no request id gets one before it is forwarded"
    );
}

/// A fake paired host that advertises agent control and serves `extra`, paired through the
/// real service and reached only over the end-to-end encrypted relay.
async fn fake_paired_host(
    extra: axum::Router,
) -> (
    tempfile::TempDir,
    crate::paired_host::service::PairedHostService,
    crate::paired_host::inventory::HostView,
    crate::paired_host::test_e2e_relay::MockE2eRelay,
) {
    use axum::routing::get;
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let gateway = axum::Router::new()
            .route(
                "/api/v1/capabilities",
                get(|| async {
                    axum::Json(serde_json::json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["directoryBrowseV1","machineWorkspaceV1","agentControlRemoteV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}}))
                }),
            )
            .merge(extra);
    let relay = crate::paired_host::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = crate::paired_host::service::PairedHostService::open_test_loopback(
        root.path().join("data"),
    );
    let host = relay.pair(&service).await;
    (root, service, host, relay)
}

async fn close_fake_host(
    root: tempfile::TempDir,
    relay: crate::paired_host::test_e2e_relay::MockE2eRelay,
) {
    relay.shutdown().await;
    ferryx_foundation::blocking::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
}

fn allow() -> AsyncAuthorizer {
    Arc::new(|| -> Result<(), ScopeError> { Ok(()) })
}

/// The paired host received the stop, then its reply was unreadable. The forward is not
/// sent again, is outcome-unknown (409), and is audited once under the device.
#[tokio::test]
async fn a_stop_whose_reply_is_lost_after_delivery_is_outcome_unknown_and_never_resent() {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let host = axum::Router::new().route(
        "/api/v1/agent-control/sessions/s-1/stop",
        axum::routing::post(move || {
            let counted = Arc::clone(&counted);
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (axum::http::StatusCode::OK, "not json")
            }
        }),
    );
    let (root, service, view, relay) = fake_paired_host(host).await;
    let (_backend, state) = pane("agent-control-lost-reply", CLAUDE_APPROVAL);
    state.set_paired_hosts(service);

    let error = forward_as(
        &state,
        view.host_id.clone(),
        AgentControlOp::Stop {
            session_id: "s-1".into(),
            request_id: None,
        },
        "device-1",
        allow(),
        None,
    )
    .await
    .expect_err("an unreadable reply after delivery is not a success");

    assert_eq!(
        error.code,
        ScopeErrorCode::OperationOutcomeUnknown,
        "{}",
        error.message
    );
    assert_eq!(reference_chat_status(error.code), StatusCode::CONFLICT);
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the host saw exactly one stop"
    );
    let audit = state.agent_control_audit.recent();
    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(
        (
            audit[0].device_id.as_str(),
            audit[0].op.as_str(),
            audit[0].code.as_str()
        ),
        (
            "device-1",
            "stop",
            crate::remote::reference_chat::types::REFERENCE_OUTCOME_UNKNOWN_CODE
        )
    );
    close_fake_host(root, relay).await;
}

#[cfg(feature = "hub")]
struct SilentControl;

#[cfg(feature = "hub")]
#[async_trait::async_trait]
impl ferryx_hub::supervisor::panel_contract::SessionControl for SilentControl {
    async fn stop(
        &self,
        _: &ferryx_hub::supervisor::panel_contract::SessionRef,
    ) -> ferryx_hub::error::Result<()> {
        Ok(())
    }
    async fn send(
        &self,
        _: &ferryx_hub::supervisor::panel_contract::SessionRef,
        _: &str,
    ) -> ferryx_hub::error::Result<()> {
        Ok(())
    }
    async fn answer(
        &self,
        _: &ferryx_hub::supervisor::panel_contract::SessionRef,
        _: &str,
        _: Option<&str>,
        _: usize,
    ) -> ferryx_hub::error::Result<Option<String>> {
        Ok(None)
    }
    async fn read_tail(
        &self,
        _: &ferryx_hub::supervisor::panel_contract::SessionRef,
        _: usize,
    ) -> ferryx_hub::error::Result<String> {
        Ok(String::new())
    }
}

/// Sends the summary of every action-log write to the test, in order.
#[cfg(feature = "hub")]
struct ActionTap(tokio::sync::mpsc::UnboundedSender<String>);

#[cfg(feature = "hub")]
impl ferryx_hub::supervisor::autonomy::PanelPublisher for ActionTap {
    fn decision(
        &self,
        _: &ferryx_hub::supervisor::panel_contract::SessionRef,
        _: Option<&ferryx_hub::supervisor::panel_contract::Escalation>,
    ) {
    }
    fn action(&self, action: &ferryx_hub::supervisor::panel_contract::ActionEntry) {
        let _ = self.0.send(action.summary.clone());
    }
    fn rules(&self, _: &[ferryx_hub::supervisor::panel_contract::StandingRule]) {}
}

#[cfg(feature = "hub")]
fn omarchy_blocked() -> ferryx_hub::supervisor::panel_contract::FleetSession {
    use ferryx_hub::supervisor::panel_contract::{FleetSession, PendingPrompt, SessionRef};
    FleetSession {
        session_ref: SessionRef::new("omarchy", "s-1"),
        host_id: "omarchy".into(),
        host_label: "omarchy".into(),
        title: "ferryx".into(),
        cwd: "/nonexistent/forward-answer-test".into(),
        agent: "claude".into(),
        state: "blocked".into(),
        state_source: "screen".into(),
        screen_readable: true,
        event_sequence: None,
        fault_id: None,
        fault_at_ms: None,
        conversation_id: None,
        agent_reported_at_ms: None,
        agent_released: None,
        agent_present: None,
        output_at_ms: None,
        screen_working: None,
        state_since_ms: None,
        screen_changed_at_ms: None,
        pending_prompt: Some(PendingPrompt {
            custom_option_index: None,
            origin: ferryx_hub::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p1".into(),
            kind: "question".into(),
            question: "Which package manager should I use?".into(),
            command: None,
            options: vec!["npm".into(), "pnpm".into()],
            screen_revision: Some("rev-1".into()),
        }),
        last_assistant_line: None,
        updated_at_ms: 1,
        stale: false,
        health: None,
        attention: None,
        reason: None,
        branch: None,
        episode_id: None,
        completed_at_ms: None,
        last_seen_at_ms: None,
        lease_expires_at_ms: None,
        outcome: None,
        workspace_id: None,
        settled_at_ms: None,
        snooze_until_ms: None,
        triage_revision: None,
        last_action: None,
        summary_text: None,
        summary_updated_at_ms: None,
        summary_stale: None,
        account_id: None,
        account_label: None,
        host_resource_ref: None,
        delivery_state: None,
        draft_held: None,
        unsupervised: None,
        turn_duration_ms: None,
    }
}

#[cfg(feature = "hub")]
fn forwarded_tap() -> AgentControlOp {
    AgentControlOp::Answer {
        session_id: "s-1".into(),
        prompt_id: "p1".into(),
        screen_revision: "rev-1".into(),
        answer: ReferencePromptAnswer {
            option_index: Some(1),
            ..Default::default()
        },
        request_id: Some("tap-1".into()),
    }
}

/// A forwarded owner tap joins the answer history exactly when the paired host accepted it:
/// recorded once on success, left unsettled on a stale screen and on a lost reply.
#[cfg(feature = "hub")]
#[tokio::test]
async fn a_forwarded_owner_tap_is_recorded_only_when_the_paired_host_accepted_it() {
    use axum::routing::post;
    let answers = axum::Router::new().route(
            "/api/v1/agent-control/sessions/s-1/answer",
            post(|| async {
                axum::Json(serde_json::json!({"receipt": {"stage": "accepted", "target": {"hostId": "local", "backendSessionId": "s-1"}}}))
            }),
        );
    let conflict = axum::Router::new().route(
            "/api/v1/agent-control/sessions/s-2/answer",
            post(|| async {
                (
                    axum::http::StatusCode::CONFLICT,
                    axum::Json(serde_json::json!({"error": {"code": "REQUEST_CONFLICT", "message": "stale", "retryable": false, "requestId": "3941b9de-b16d-4d9a-ae0a-118f90fd91f4", "details": {}}})),
                )
            }),
        );
    let lost = axum::Router::new().route(
        "/api/v1/agent-control/sessions/s-3/answer",
        post(|| async { (axum::http::StatusCode::OK, "not json") }),
    );
    let (root, service, view, relay) = fake_paired_host(answers.merge(conflict).merge(lost)).await;
    let (_backend, state) = pane("agent-control-forward-history", CLAUDE_APPROVAL);
    state.set_paired_hosts(service);

    let pool = ferryx_hub::storage::memory().await.unwrap();
    let (tap, mut actions) = tokio::sync::mpsc::unbounded_channel();
    let autonomy = ferryx_hub::supervisor::autonomy::Autonomy::open(
        pool,
        Arc::new(SilentControl),
        Arc::new(ActionTap(tap)),
    )
    .await
    .unwrap();
    let claim = |op: &AgentControlOp| {
        crate::hub_runtime::panel_autonomy::owner_answer_with(&autonomy, Some(&view.host_id), op)
            .map(|pending| {
                ferryx_remote_gateway::supervisor_bridge::PendingOwnerAnswerHandle::new(
                    pending.recorded(),
                )
            })
    };
    // The prompt is tracked under the paired host's own session ref.
    let track = |session: &str| {
        let mut tracked = omarchy_blocked();
        tracked.session_ref =
            ferryx_hub::supervisor::panel_contract::SessionRef::new(&view.host_id, session);
        tracked.host_id = view.host_id.clone();
        tracked
    };
    autonomy.observe(&track("s-1")).await;

    let op = forwarded_tap();
    let pending = claim(&op).expect("the paired host's prompt is tracked");
    let accepted = forward_with(
        &state,
        view.host_id.clone(),
        op.clone(),
        "device-1",
        allow(),
        None,
        Some(pending),
    )
    .await
    .expect("the paired host accepted the tap");
    assert_eq!(accepted["receipt"]["stage"], "accepted", "{accepted}");
    let mut seen = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(summary) = actions.recv().await {
            seen.push(summary);
            if seen.iter().any(|summary| summary == "You chose pnpm") {
                break;
            }
        }
    })
    .await
    .expect("the owner's choice was recorded");
    assert_eq!(
        seen.iter()
            .filter(|summary| *summary == "You chose pnpm")
            .count(),
        1,
        "{seen:?}"
    );
    assert!(claim(&op).is_none(), "the prompt is settled: learned once");
    assert_eq!(state.agent_control_audit.recent().len(), 1);

    // A tap the host refuses as stale, and one whose reply is lost, record nothing and leave
    // the prompt claimable. Each prompt gets its own session id on the fixture host.
    for (session, expected) in [
        ("s-2", ScopeErrorCode::RequestConflict),
        ("s-3", ScopeErrorCode::OperationOutcomeUnknown),
    ] {
        autonomy.observe(&track(session)).await;
        let mut refused = forwarded_tap();
        if let AgentControlOp::Answer { session_id, .. } = &mut refused {
            *session_id = session.into();
        }
        let pending = claim(&refused).expect("tracked and unsettled");
        let error = forward_with(
            &state,
            view.host_id.clone(),
            refused.clone(),
            "device-1",
            allow(),
            None,
            Some(pending),
        )
        .await
        .expect_err("not accepted");
        assert_eq!(error.code, expected, "{session}: {}", error.message);
        assert!(
            claim(&refused).is_some(),
            "{session}: nothing was recorded, the prompt is still open"
        );
    }
    while let Ok(summary) = actions.try_recv() {
        assert_ne!(
            summary, "You chose pnpm",
            "a refused or lost tap recorded an owner choice"
        );
    }
    close_fake_host(root, relay).await;
}

#[tokio::test]
async fn a_stop_by_session_ref_interrupts_the_pane_with_no_hub_open() {
    let session_id = "agent-control-stop-by-ref";
    let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
    // No hub is open in this test, so a stop that needed one could not succeed.
    assert!(!crate::hub_runtime::supervisor_available());
    let (host_id, backend_id) = agent_target(&format!("local:{session_id}"), "local").unwrap();
    assert_eq!(host_id, None);

    let result = handle_as(
        &state,
        AgentControlOp::Stop {
            session_id: backend_id,
            request_id: None,
        },
        "device-1",
        None,
    )
    .await
    .expect("the stop is accepted");

    assert_eq!(result["receipt"]["stage"], "accepted", "{result}");
    assert_eq!(
        backend.writes.lock().expect("writes").clone(),
        vec![b"\x1b".to_vec()]
    );
    assert!(
        backend.signals.lock().expect("signals").is_empty(),
        "stop never signals the process"
    );
    let audit = state.agent_control_audit.latest(1);
    assert_eq!(
        (
            audit[0].op.as_str(),
            audit[0].device_id.as_str(),
            audit[0].code.as_str()
        ),
        ("stop", "device-1", "OK")
    );
}

#[tokio::test]
async fn a_decision_tap_on_another_card_is_a_typed_conflict_and_types_nothing() {
    let session_id = "agent-control-decision-stale";
    let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
    let (prompt_id, revision) = pending_prompt(&state, session_id).await;
    let tap = |prompt_id: &str| {
        let body = DecisionAnswerBody {
            prompt_id: prompt_id.to_string(),
            screen_revision: revision.to_string(),
            option_index: Some(0),
            custom_text: None,
            request_id: None,
            supervisor_id: None,
        };
        decision_answer_op(session_id.to_string(), body)
    };

    let stale = handle_as(
        &state,
        tap(&another_occurrence(&prompt_id)),
        "device-1",
        None,
    )
    .await
    .expect_err("a card the pane no longer shows is refused");
    assert_eq!(
        stale.code,
        ScopeErrorCode::RequestConflict,
        "{}",
        stale.message
    );
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "nothing typed on a stale tap"
    );
    assert_eq!(
        state.agent_control_audit.latest(1)[0].code,
        "REQUEST_CONFLICT"
    );

    handle_as(&state, tap(&prompt_id), "device-1", None)
        .await
        .expect("the current card is answered");
    assert!(!backend.writes.lock().expect("writes").is_empty());
    assert_eq!(state.agent_control_audit.latest(1)[0].op, "answer");
}

#[test]
fn a_remote_receipt_carries_the_paired_host_id_and_other_results_do_not() {
    let mut receipt = serde_json::json!({
        "receipt": {
            "requestId": "r1",
            "target": {
                "hostId": "local",
                "ownerId": "owner",
                "epoch": "1",
                "backendSessionId": "pane-1"
            },
            "stage": "accepted"
        }
    });
    stamp_remote_receipt_host(&mut receipt, "https://relay.example/host/other");
    assert_eq!(
        receipt["receipt"]["target"]["hostId"],
        "https://relay.example/host/other"
    );
    assert_eq!(receipt["receipt"]["target"]["backendSessionId"], "pane-1");

    let mut listed = serde_json::json!({"sessions": [{"sessionId": "pane-1"}]});
    stamp_remote_receipt_host(&mut listed, "https://relay.example/host/other");
    assert!(listed.get("receipt").is_none());
    assert_eq!(listed["sessions"][0]["sessionId"], "pane-1");
}

fn turn(
    role: reference_types::ReferenceTurnRole,
    parts: Vec<reference_types::ReferencePart>,
) -> reference_types::ReferenceTurn {
    reference_types::ReferenceTurn {
        role,
        started_at: None,
        ended_at: None,
        source: None,
        parts,
        abandoned: None,
        id: None,
        meta: None,
    }
}

fn text(text: &str) -> reference_types::ReferencePart {
    reference_types::ReferencePart::Text {
        text: text.to_string(),
        phase: None,
        id: None,
    }
}

#[test]
fn the_last_assistant_line_is_the_newest_assistant_text_cut_to_the_cap() {
    use reference_types::ReferenceTurnRole::{Assistant, User};
    assert_eq!(last_assistant_line_of(&[]), None);
    let turns = vec![
        turn(Assistant, vec![text("older answer")]),
        turn(Assistant, vec![text("First line\n\nSecond line  \n\n")]),
        turn(User, vec![text("a later user message")]),
    ];
    assert_eq!(
        last_assistant_line_of(&turns).as_deref(),
        Some("Second line")
    );
    let long = vec![turn(Assistant, vec![text(&"x".repeat(500))])];
    assert_eq!(
        last_assistant_line_of(&long).map(|line| line.chars().count()),
        Some(LAST_ASSISTANT_LINE_MAX_CHARS)
    );
    let no_text = vec![turn(
        Assistant,
        vec![reference_types::ReferencePart::Thinking {
            text: "hmm".into(),
            id: None,
        }],
    )];
    assert_eq!(last_assistant_line_of(&no_text), None);
}

#[tokio::test]
async fn a_list_entry_carries_the_last_assistant_line_key_null_when_unavailable() {
    let session_id = "agent-control-last-line";
    let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
    let listed = handle(&state, AgentControlOp::List).await.expect("list");
    let entry = &listed["sessions"][0];
    assert!(entry.get("lastAssistantLine").is_some(), "{listed}");
    assert!(
        entry["lastAssistantLine"].is_null(),
        "a pane with no transcript has no line: {listed}"
    );
    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.to_string(),
        },
    )
    .await
    .expect("read");
    assert!(read["session"].get("lastAssistantLine").is_some(), "{read}");
}

#[tokio::test]
async fn list_excludes_paired_proxy_sessions() {
    let proxy_id = "daemon-session:paired-proxy-1";
    let (_proxy_backend, proxy_state) = pane(proxy_id, CLAUDE_APPROVAL);
    let listed_proxy = handle(&proxy_state, AgentControlOp::List)
        .await
        .expect("list");
    let proxy_sessions = listed_proxy["sessions"].as_array().expect("sessions array");
    assert!(
        proxy_sessions.is_empty(),
        "paired proxy sessions must not appear in local AgentControlOp::List: {listed_proxy}"
    );

    let local_id = "local-pane-1";
    let (_local_backend, local_state) = pane(local_id, CLAUDE_APPROVAL);
    let listed_local = handle(&local_state, AgentControlOp::List)
        .await
        .expect("list");
    let local_sessions = listed_local["sessions"].as_array().expect("sessions array");
    assert_eq!(local_sessions.len(), 1, "{listed_local}");
    assert_eq!(local_sessions[0]["sessionId"], local_id);
}

fn reading(
    session_id: &str,
    state: AgentControlState,
    source: AgentStateSource,
) -> events::ObservationDraft {
    events::ObservationDraft {
        session_id: session_id.to_string(),
        state,
        state_source: source,
        tier: AgentTier::Native,
        prompt_id: None,
        kind: None,
        screen_revision: None,
        workspace_id: None,
        outcome: None,
        lease_expires_at_ms: None,
        interrupted: false,
    }
}

#[tokio::test]
async fn a_plain_shell_has_no_return_or_lease_metadata() {
    let id = "fleet-plain-shell";
    let (_backend, state) = pane(id, "$ ");
    let observed = observe(&state, id).await.unwrap();
    assert_eq!(observed.entry["attention"]["group"], "seen");
    for key in [
        "episodeId",
        "completedAtMs",
        "lastSeenAtMs",
        "leaseExpiresAtMs",
        "outcome",
    ] {
        assert_eq!(
            observed.entry.get(key),
            Some(&serde_json::Value::Null),
            "{key}"
        );
    }
}

#[tokio::test]
async fn passive_reads_preserve_the_verified_lease_even_after_expiry() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let id = "fleet-verified-lease";
    let (_backend, mut state) = pane(id, "$ ");
    let now = Arc::new(AtomicI64::new(observed_at_ms()));
    let clock = Arc::clone(&now);
    Arc::get_mut(&mut state).unwrap().agent_events = Arc::new(events::AgentEventBus::with_clock(
        16,
        Box::new(move || clock.load(Ordering::SeqCst)),
    ));
    let revision = observe(&state, id).await.unwrap().entry["screenRevision"]
        .as_str()
        .unwrap()
        .to_string();
    let expires = now.load(Ordering::SeqCst) + 5_000;
    state.agent_events.publish(events::ObservationDraft {
        screen_revision: Some(revision),
        lease_expires_at_ms: Some(expires),
        ..reading(id, AgentControlState::Working, AgentStateSource::Provider)
    });
    state.agent_events.set_verified_lease(id, Some(expires));
    let before = observe(&state, id).await.unwrap();
    assert_eq!(before.entry["state"], "working");
    assert_eq!(before.entry["leaseExpiresAtMs"], expires);
    now.store(expires + 1, Ordering::SeqCst);
    let after = observe(&state, id).await.unwrap();
    assert_eq!(after.entry["leaseExpiresAtMs"], expires);
    assert_eq!(state.agent_events.verified_lease(id), Some(expires));
    let fleet = ferryx_hub_proto::fleet::merge_sessions(
        &std::collections::HashMap::new(),
        &[ferryx_hub_proto::fleet::InventoryEntry {
            host_id: "h".into(),
            sessions: vec![after.entry],
            error: None,
            stale: false,
        }],
        1,
    );
    assert_eq!(fleet[0].lease_expires_at_ms, Some(expires));
    state.agent_events.set_verified_lease(id, None);
    assert!(observe(&state, id).await.unwrap().entry["leaseExpiresAtMs"].is_null());
}

#[tokio::test]
async fn a_mid_turn_failure_has_an_error_outcome_and_return_timestamp() {
    let id = "fleet-mid-turn-failure";
    let (root, _backend, state) = durable_prompt_pane(id, "$ ").await;
    let revision = observe(&state, id).await.unwrap().entry["screenRevision"]
        .as_str()
        .unwrap()
        .to_string();
    let seen = state.agent_events.publish(events::ObservationDraft {
        screen_revision: Some(revision),
        ..reading(id, AgentControlState::Idle, AgentStateSource::Provider)
    });
    state
        .machine_services
        .as_ref()
        .unwrap()
        .sessions
        .agent_state_hub()
        .publish_canonical(crate::daemon::agent_state::AgentState {
            session_id: id.into(),
            state: "idle".into(),
            agent: Some("omo".into()),
            provider_session: None,
            detail: None,
            origin: crate::daemon::protocol::AgentStateOrigin::ProcessReleased,
            outcome: Some(crate::daemon::protocol::AgentOutcome::Error),
            kind: None,
        });
    assert!(state
        .machine_services
        .as_ref()
        .unwrap()
        .sessions
        .agent_control_failed(id));
    assert_eq!(
        state.agent_events.completed_at_ms(id),
        None,
        "exercise the failure fallback"
    );
    let observed = observe(&state, id).await.unwrap();
    assert_eq!(observed.entry["outcome"], "error");
    assert!(seen.state_since_ms.is_some());
    assert_eq!(
        observed.entry["completedAtMs"],
        serde_json::json!(seen.state_since_ms)
    );
    assert_eq!(observed.entry["attention"]["group"], "needsYou");
    let fleet = ferryx_hub_proto::fleet::merge_sessions(
        &std::collections::HashMap::new(),
        &[ferryx_hub_proto::fleet::InventoryEntry {
            host_id: "h".into(),
            sessions: vec![observed.entry],
            error: None,
            stale: false,
        }],
        1,
    );
    assert_eq!(fleet[0].outcome.as_deref(), Some("error"));
    assert_eq!(fleet[0].completed_at_ms, seen.state_since_ms);
    ferryx_foundation::blocking::run_blocking(move || {
        drop(root);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_agent_that_left_is_listed_as_released_and_its_shell_takes_no_send() {
    use crate::daemon::protocol::AgentStateOrigin;
    use crate::remote::state::PaneAgent;

    let id = "agent-control-released";
    let (root, backend, state) = durable_prompt_pane(id, "$ ").await;
    let services = state.machine_services.as_ref().unwrap();
    let hub = services.sessions.agent_state_hub();
    // The first case is an agent the daemon before this one knew and no listing has shown.
    for (origin, agent, released, present) in [
        (AgentStateOrigin::ProcessObserved, None, false, false),
        (
            AgentStateOrigin::ProcessObserved,
            Some(PaneAgent::Listed),
            false,
            true,
        ),
        (
            AgentStateOrigin::ProcessReleased,
            Some(PaneAgent::Left),
            true,
            false,
        ),
    ] {
        state.note_pane_agent(id, agent);
        hub.publish_canonical(crate::daemon::agent_state::AgentState {
            session_id: id.into(),
            state: "idle".into(),
            agent: Some("claude".into()),
            provider_session: Some(crate::daemon::protocol::AgentProviderSession {
                launcher: None,
                key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
                id: "released-conversation".into(),
                transcript_path: None,
            }),
            detail: None,
            origin,
            outcome: None,
            kind: None,
        });
        let mut listed = handle(&state, AgentControlOp::List).await.unwrap();
        let entry = listed["sessions"][0].take();
        assert_eq!(entry["agentReleased"], released);
        let fleet = ferryx_hub_proto::fleet::merge_sessions(
            &std::collections::HashMap::new(),
            &[ferryx_hub_proto::fleet::InventoryEntry {
                host_id: "h".into(),
                sessions: vec![entry],
                error: None,
                stale: false,
            }],
            1,
        );
        assert_eq!(fleet[0].agent_released, Some(released));
        assert_eq!(fleet[0].agent_present, Some(present));
        assert_eq!(
            fleet[0].conversation_id.as_deref(),
            Some("released-conversation")
        );
    }

    // Decision 1: nothing is typed into the shell an agent left.
    let refused = handle(&state, send_op(id, "sup-tool-released"))
        .await
        .expect_err("a send to a pane its agent left is refused");
    assert_eq!(
        ferryx_agent_control::delivery::GateRefusal::of_error(&refused),
        Some(ferryx_agent_control::delivery::GateRefusal::Shell.code()),
        "{}",
        refused.message
    );
    assert!(backend.writes.lock().expect("writes").is_empty());
    ferryx_foundation::blocking::run_blocking(move || {
        drop(root);
        Ok(())
    })
    .await
    .unwrap();
}

/// An agent inside tmux is in no process listing of its pane: its own screen shows that it is
/// there, and another agent's does not.
#[tokio::test]
async fn an_agent_only_its_screen_shows_is_present() {
    let id = "agent-control-in-tmux";
    let rule = "\u{2500}".repeat(40);
    let screen = format!(
        "{rule}\n\u{276f} Try \"fix lint errors\"\n{rule}\n  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle)\n[work] 0:claude*"
    );
    let (root, _backend, state) = durable_prompt_pane(id, &screen).await;
    let services = state.machine_services.as_ref().unwrap();
    let hub = services.sessions.agent_state_hub();
    for (agent, present) in [("claude", true), ("codex", false)] {
        hub.publish_canonical(crate::daemon::agent_state::AgentState {
            session_id: id.into(),
            state: "idle".into(),
            agent: Some(agent.into()),
            provider_session: None,
            detail: None,
            origin: crate::daemon::protocol::AgentStateOrigin::ProcessObserved,
            outcome: None,
            kind: None,
        });
        let listed = handle(&state, AgentControlOp::List).await.unwrap();
        let entry = &listed["sessions"][0];
        assert_eq!(entry["agentReleased"], false, "{agent}");
        assert_eq!(entry["agentPresent"], present, "{agent}");
    }
    ferryx_foundation::blocking::run_blocking(move || {
        drop(root);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_blocked_turn_completes_with_episode_and_return_metadata() {
    let id = "fleet-blocked-return";
    let (_backend, state) = pane(id, "$ ");
    for status in [
        AgentControlState::Working,
        AgentControlState::Blocked,
        AgentControlState::Idle,
    ] {
        state
            .agent_events
            .publish(reading(id, status, AgentStateSource::Provider));
    }
    let observed = observe(&state, id).await.unwrap();
    let completed = state
        .agent_events
        .completed_at_ms(id)
        .expect("the turn completed");
    let episode = state
        .agent_events
        .episode_id(id)
        .expect("a completion episode");
    assert_eq!(observed.entry["completedAtMs"], completed);
    assert_eq!(observed.entry["episodeId"], episode);
    assert_eq!(observed.entry["attention"]["group"], "unread");
    assert!(observed.entry["leaseExpiresAtMs"].is_null());
    state.agent_events.acknowledge(id);
    let acknowledged = observe(&state, id).await.unwrap();
    assert_eq!(
        acknowledged.entry["lastSeenAtMs"],
        serde_json::json!(state.agent_events.last_seen_at_ms(id))
    );
    assert!(acknowledged.entry["lastSeenAtMs"].is_i64());
    let fleet = ferryx_hub_proto::fleet::merge_sessions(
        &std::collections::HashMap::new(),
        &[ferryx_hub_proto::fleet::InventoryEntry {
            host_id: "h".into(),
            sessions: vec![acknowledged.entry.clone()],
            error: None,
            stale: false,
        }],
        1,
    );
    assert_eq!(fleet[0].episode_id.as_deref(), Some(episode.as_str()));
    assert_eq!(fleet[0].completed_at_ms, Some(completed));
    assert_eq!(
        fleet[0].last_seen_at_ms,
        state.agent_events.last_seen_at_ms(id)
    );
    assert_eq!(fleet[0].workspace_id, None);
}

#[tokio::test]
async fn a_provider_working_to_idle_edge_with_no_outcome_is_unread() {
    let session_id = "agent-control-attention-edge";
    let (_backend, state) = pane(session_id, "$ ");
    let attention = |read: &serde_json::Value| read["session"]["attention"].clone();
    let before = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.to_string(),
        },
    )
    .await
    .expect("read");
    assert_eq!(attention(&before)["axes"]["completion"], "none", "{before}");
    assert_ne!(attention(&before)["group"], "unread", "{before}");

    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    let after = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.to_string(),
        },
    )
    .await
    .expect("read");
    let attention = attention(&after);
    assert_eq!(attention["axes"]["completion"], "reported", "{after}");
    assert_eq!(attention["axes"]["read"], "unread", "{after}");
    assert_eq!(attention["axes"]["ownership"], "owner", "{after}");
    assert_eq!(attention["group"], "unread", "{after}");

    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    let again = state.agent_events.completion(session_id);
    assert_eq!(again, None, "a new turn ends the completion episode");
}

#[tokio::test]
async fn delayed_episode_ack_keeps_the_new_completion_unread() {
    let id = "episode-ack-race";
    let (_backend, state) = pane(id, "$ ");
    state.agent_events.publish(events::ObservationDraft {
        prompt_id: Some("a".into()),
        ..reading(id, AgentControlState::Blocked, AgentStateSource::Provider)
    });
    let episode_a = state.agent_events.episode_id(id).unwrap();
    state.agent_events.publish(reading(
        id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    state.agent_events.publish(reading(
        id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    let episode_b = state.agent_events.episode_id(id).unwrap();
    assert_ne!(episode_a, episode_b);
    let body: AckRequestBody =
        serde_json::from_value(serde_json::json!({ "expectedEpisode": episode_a })).unwrap();
    acknowledge_outcome_episode(&state, id, body.expected_episode.as_deref())
        .await
        .unwrap();
    assert!(
        !state.agent_events.read_state(id),
        "B was never seen by the caller"
    );
    acknowledge_outcome_episode(&state, id, Some(&episode_b))
        .await
        .unwrap();
    assert!(state.agent_events.read_state(id));
}

#[tokio::test]
async fn no_mirror_ack_still_marks_the_observing_daemon_read() {
    let id = "episode-ack-no-mirror";
    let (_backend, state) = pane(id, "$ ");
    state.agent_events.publish(reading(
        id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    state.agent_events.publish(reading(
        id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    assert!(acknowledge_read_episode(&state, id, None));
    assert!(state.agent_events.read_state(id));
}

#[tokio::test]
async fn an_acknowledged_completion_is_seen_until_the_next_one() {
    let session_id = "agent-control-attention-acked-completion";
    let (_backend, state) = pane(session_id, "$ ");
    let read = |state: Arc<RemoteGatewayState>| async move {
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        read["session"]["attention"].clone()
    };
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    assert_eq!(read(Arc::clone(&state)).await["group"], "unread");

    let acked = handle(
        &state,
        AgentControlOp::Acknowledge {
            session_id: session_id.to_string(),
            expected_episode: None,
        },
    )
    .await
    .expect("ack");
    assert_eq!(acked["session"]["read"], true, "{acked}");
    let seen = read(Arc::clone(&state)).await;
    assert_eq!(seen["axes"]["completion"], "reported", "{seen}");
    assert_eq!(seen["axes"]["read"], "read", "{seen}");
    assert_eq!(seen["group"], "seen", "{seen}");
    let frame = crate::hub_runtime::local_fleet_session(&state, session_id)
        .await
        .expect("the pane");
    let frame = serde_json::to_value(frame.attention).unwrap();
    assert_eq!(
        frame["group"], "seen",
        "the panel frame reads the same read state: {frame}"
    );

    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    assert_eq!(
        read(Arc::clone(&state)).await["group"],
        "unread",
        "a new completion starts unread"
    );
}

#[tokio::test]
async fn an_acknowledged_open_prompt_is_seen_until_a_new_prompt_id() {
    let session_id = "agent-control-attention-acked-prompt";
    let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
    let prompt = |prompt_id: &str| events::ObservationDraft {
        prompt_id: Some(prompt_id.to_string()),
        kind: Some("approval".into()),
        ..reading(
            session_id,
            AgentControlState::Blocked,
            AgentStateSource::Screen,
        )
    };
    let read = |state: Arc<RemoteGatewayState>| async move {
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        read["session"].clone()
    };
    state.agent_events.publish(prompt("p1"));
    assert_eq!(
        read(Arc::clone(&state)).await["attention"]["group"],
        "needsYou"
    );

    handle(
        &state,
        AgentControlOp::Acknowledge {
            session_id: session_id.to_string(),
            expected_episode: None,
        },
    )
    .await
    .expect("ack");
    let seen = read(Arc::clone(&state)).await;
    assert_eq!(
        seen["attention"]["axes"]["demand"], "approval",
        "the prompt stays open: {seen}"
    );
    assert!(
        seen["pending"].is_object(),
        "an ack never answers the prompt: {seen}"
    );
    assert_eq!(seen["attention"]["group"], "seen", "{seen}");
    state.agent_events.publish(prompt("p1"));
    assert_eq!(
        read(Arc::clone(&state)).await["attention"]["group"],
        "seen",
        "the same prompt stays seen"
    );

    state.agent_events.publish(prompt("p2"));
    assert_eq!(
        read(Arc::clone(&state)).await["attention"]["group"],
        "needsYou",
        "a new prompt id needs you again"
    );
}

#[tokio::test]
async fn attention_of_a_pane_with_an_open_approval_needs_you() {
    let session_id = "agent-control-attention-approval";
    let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
    let listed = handle(&state, AgentControlOp::List).await.expect("list");
    let attention = &listed["sessions"][0]["attention"];
    assert_eq!(attention["axes"]["demand"], "approval", "{listed}");
    assert_eq!(attention["axes"]["activity"], "stopped", "{listed}");
    assert_eq!(attention["group"], "needsYou", "{listed}");
}

#[test]
fn attention_axes_map_prompt_kinds_failure_and_state() {
    use ferryx_hub_proto::supervisor::panel_contract::{
        AttentionActivity, AttentionCompletion, AttentionDemand, AttentionOwnership, AttentionRead,
    };
    use reference_types::ReferencePromptKind as K;
    let axes = |state, pending, failed, completed| {
        attention_axes(
            state,
            pending,
            failed,
            completed,
            AttentionRead::Unread,
            AttentionOwnership::Owner,
            None,
        )
    };
    assert_eq!(
        axes(AgentControlState::Blocked, Some(K::Question), false, false).demand,
        AttentionDemand::Question
    );
    assert_eq!(
        axes(AgentControlState::Blocked, Some(K::Menu), false, false).demand,
        AttentionDemand::Question
    );
    assert_eq!(
        axes(AgentControlState::Blocked, Some(K::Approval), true, false).demand,
        AttentionDemand::Approval
    );
    assert_eq!(
        axes(AgentControlState::Blocked, Some(K::Plan), false, false).demand,
        AttentionDemand::Approval
    );
    assert_eq!(
        axes(AgentControlState::Idle, None, true, false).demand,
        AttentionDemand::Error
    );
    assert_eq!(
        axes(AgentControlState::Idle, None, false, false).demand,
        AttentionDemand::None
    );
    assert_eq!(
        axes(AgentControlState::Working, None, false, false).activity,
        AttentionActivity::Working
    );
    assert_eq!(
        axes(AgentControlState::Unknown, None, false, false).activity,
        AttentionActivity::Unknown
    );
    assert_eq!(
        axes(AgentControlState::Idle, None, false, true).completion,
        AttentionCompletion::Reported
    );
}

#[test]
fn inbox_asks_map_to_a_question_or_an_unread_report() {
    use ferryx_hub_proto::supervisor::panel_contract::{
        AttentionCompletion, AttentionDemand, AttentionOwnership, AttentionRead,
    };
    let axes = |inbox| {
        attention_axes(
            AgentControlState::Working,
            None,
            false,
            false,
            AttentionRead::Read,
            AttentionOwnership::Owner,
            inbox,
        )
    };
    let blocking = axes(Some(InboxDemand::Blocking));
    assert_eq!(blocking.demand, AttentionDemand::Question);
    let report = axes(Some(InboxDemand::NonBlocking));
    assert_eq!(
        (report.demand, report.completion, report.read),
        (
            AttentionDemand::None,
            AttentionCompletion::Reported,
            AttentionRead::Unread
        )
    );
    let none = axes(None);
    assert_eq!(
        (none.demand, none.completion, none.read),
        (
            AttentionDemand::None,
            AttentionCompletion::None,
            AttentionRead::Read
        )
    );
}

#[test]
fn a_held_human_draft_refuses_supervisor_input_with_its_code() {
    let input = reference_input::ReferenceInputQueue::new();
    assert!(refuse_if_human_typing_at(&input, "draft-pane", 1).is_ok());
    input.observe_human_input("draft-pane", b"half a thought");
    let refused = refuse_if_human_typing_at(&input, "draft-pane", 1).expect_err("a draft refuses");
    assert_eq!(refused.code, ScopeErrorCode::ControlConflict);
    assert_eq!(refused.details["refusalCode"], "HUMAN_DRAFT_PRESENT");
    input.observe_human_input("draft-pane", b"\r");
    assert!(
        refuse_if_human_typing_at(&input, "draft-pane", 1).is_ok(),
        "Enter submits the draft"
    );

    note_human_keystrokes_bytes("draft-pane-global", b"draft");
    assert_eq!(
        reference_chat_runtime()
            .input
            .check_human_draft_before_write("draft-pane-global"),
        Err(reference_input::RefusalCode::HumanDraftPresent)
    );
    reference_chat_runtime()
        .input
        .observe_human_key_frame("draft-pane-global", b"\x1b");
}

/// sps-iv4: the owner pressed Escape in a supervisor pane (one write of the lone byte) and every
/// queued message after it was held as HUMAN_DRAFT_UNKNOWN. Escape alone is a key that clears
/// the draft, not the start of a sequence still to come.
#[test]
fn escape_pressed_alone_leaves_no_unknown_draft() {
    note_human_keystrokes_bytes("escape-pane-global", b"\x1b");
    assert_eq!(
        reference_chat_runtime()
            .input
            .check_human_draft_before_write("escape-pane-global"),
        Ok(())
    );
    note_human_keystrokes_bytes("escape-pane-global", b"half");
    note_human_keystrokes_bytes("escape-pane-global", b"\x1b");
    assert_eq!(
        reference_chat_runtime()
            .input
            .check_human_draft_before_write("escape-pane-global"),
        Ok(()),
        "Escape clears what was typed, as the agent's own input line does"
    );
}

#[test]
fn the_switch_governs_every_team_op_but_ask() {
    use crate::agent_control::{AskPayload, ScheduledSendPayload, SendMode};
    let device = DeviceInfo {
        id: "dev-1".into(),
        name: "phone".into(),
        permission: DevicePermission::Control,
        access_scope: DeviceAccessScope::Machine,
        created_at: 0,
        last_seen_at: 0,
        revoked: false,
        installation_id: None,
        attach_public_key: None,
        account_machine_id: None,
        ssh_login_grant: false,
    };
    let ask = AgentControlOp::Ask(AskPayload {
        request_id: "ask-1".into(),
        session_id: "pane".into(),
        question: "Ship it?".into(),
        options: Vec::new(),
        expires_at_ms: None,
        hold: Default::default(),
        deliver_to_session: false,
        expected_conversation_id: None,
    });
    let send = AgentControlOp::ScheduledSend(ScheduledSendPayload {
        request_id: "send-1".into(),
        session_id: "pane".into(),
        text: "go".into(),
        mode: SendMode::AfterTurn,
        expected_conversation_id: None,
        receipt: false,
    });
    assert!(
        policy::authorize_agent_control_op(&device, &ask, false).is_ok(),
        "A7: ask works with the switch off"
    );
    assert_eq!(
        policy::authorize_agent_control_op(&device, &send, false)
            .unwrap_err()
            .code,
        ScopeErrorCode::Forbidden
    );
    assert!(policy::authorize_agent_control_op(&device, &send, true).is_ok());
}

#[test]
fn stale_remote_working_detector_only_trips_for_silent_ssh_provider_working() {
    let start = 1_000_000;
    let stale_now = start + REMOTE_WORKING_STALE_MS;
    assert!(is_stale_remote_working(
        true,
        AgentControlState::Working,
        AgentStateSource::Provider,
        Some(start),
        None,
        stale_now,
    ));
    assert!(
        !is_stale_remote_working(
            true,
            AgentControlState::Working,
            AgentStateSource::Provider,
            Some(start),
            Some(stale_now - 60_000),
            stale_now,
        ),
        "recent screen output keeps an active remote turn working"
    );
    assert!(
        !is_stale_remote_working(
            false,
            AgentControlState::Working,
            AgentStateSource::Provider,
            Some(start),
            None,
            stale_now,
        ),
        "local sessions rely on the foreground process observer, not a remote TTL"
    );
}

#[tokio::test]
async fn an_explicit_completion_survives_the_provider_signal_clearing() {
    let session_id = "agent-control-empty-shell-no-unread";
    let (_backend, state) = pane(session_id, "$ ");
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    // The provider signal clears, but the explicit completion is still a genuine signal.
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Unknown,
        AgentStateSource::None,
    ));
    let after = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.to_string(),
        },
    )
    .await
    .expect("read");
    assert_eq!(
        after["session"]["attention"]["axes"]["completion"], "reported",
        "{after}"
    );
    assert_eq!(after["session"]["attention"]["group"], "unread", "{after}");
}

#[cfg(feature = "hub")]
struct InertControl;

#[cfg(feature = "hub")]
#[async_trait::async_trait]
impl ferryx_hub::supervisor::panel_contract::SessionControl for InertControl {
    async fn stop(
        &self,
        _: &ferryx_hub::supervisor::panel_contract::SessionRef,
    ) -> ferryx_hub::error::Result<()> {
        Ok(())
    }
    async fn send(
        &self,
        _: &ferryx_hub::supervisor::panel_contract::SessionRef,
        _: &str,
    ) -> ferryx_hub::error::Result<()> {
        Ok(())
    }
    async fn answer(
        &self,
        _: &ferryx_hub::supervisor::panel_contract::SessionRef,
        _: &str,
        _: Option<&str>,
        _: usize,
    ) -> ferryx_hub::error::Result<Option<String>> {
        Err(ferryx_hub::error::HubError::message(
            "this test never answers",
        ))
    }
    async fn read_tail(
        &self,
        _: &ferryx_hub::supervisor::panel_contract::SessionRef,
        _: usize,
    ) -> ferryx_hub::error::Result<String> {
        Ok(String::new())
    }
}

/// Autonomy over an in-memory hub whose owner channel refreshes this computer's panes.
#[cfg(feature = "hub")]
async fn refreshing_autonomy(
    state: &Arc<RemoteGatewayState>,
) -> Arc<ferryx_hub::supervisor::autonomy::Autonomy> {
    use crate::hub_runtime::panel_autonomy::{OwnerChannel, SessionRefresh};
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let slot: Arc<std::sync::OnceLock<Arc<ferryx_hub::supervisor::autonomy::Autonomy>>> =
        Arc::default();
    let sources = {
        let slot = Arc::clone(&slot);
        Arc::new(move || {
            slot.get().map_or_else(Default::default, |autonomy| {
                ferryx_hub::fleet::PanelSources {
                    log: Some(autonomy.action_log()),
                    rules: Some(autonomy.rule_store()),
                    escalations: Some(autonomy.escalation_source()),
                    work: None,
                }
            })
        })
    };
    let channel = OwnerChannel {
        sessions: Some(SessionRefresh {
            state: Arc::downgrade(state),
            sources,
        }),
    };
    let autonomy = ferryx_hub::supervisor::autonomy::Autonomy::open(
        pool,
        Arc::new(InertControl),
        Arc::new(channel),
    )
    .await
    .unwrap();
    let _ = slot.set(Arc::clone(&autonomy));
    autonomy
}

/// The next `panel.session` frame for `session_ref` on the process-wide owner channel.
#[cfg(feature = "hub")]
async fn next_panel_session(
    frames: &mut tokio::sync::broadcast::Receiver<serde_json::Value>,
    session_ref: &str,
) -> serde_json::Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match frames.recv().await {
                Ok(frame)
                    if frame["type"] == "panel.session" && frame["sessionRef"] == session_ref =>
                {
                    return frame["session"].clone()
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("the owner channel closed")
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no panel.session for {session_ref}"))
}

#[cfg(feature = "hub")]
fn local_ref(session_id: &str) -> ferryx_hub::supervisor::panel_contract::SessionRef {
    ferryx_hub::supervisor::panel_contract::SessionRef::new(
        &reference_files::reference_host_id(),
        session_id,
    )
}

#[cfg(feature = "hub")]
#[tokio::test]
async fn a_decision_opened_or_resolved_emits_an_overlaid_panel_session() {
    let session_id = format!("attention-decision-{}", uuid::Uuid::new_v4().simple());
    let (_backend, state) = pane(&session_id, CLAUDE_APPROVAL);
    let autonomy = refreshing_autonomy(&state).await;
    let session_ref = local_ref(&session_id);
    let mut frames = crate::hub_runtime::subscribe_panel_events();
    let sequence = state.agent_events.head();

    let mut session = crate::hub_runtime::local_fleet_session(&state, &session_id)
        .await
        .expect("the pane");
    session.session_ref = session_ref.clone();
    autonomy.observe(&session).await;
    assert_eq!(
        autonomy.escalation_source().pending().await.unwrap().len(),
        1,
        "a decision opened"
    );
    let opened = next_panel_session(&mut frames, session_ref.as_str()).await;
    assert_eq!(
        opened["attention"]["axes"]["ownership"], "owner",
        "{opened}"
    );
    assert_eq!(opened["attention"]["group"], "needsYou", "{opened}");

    autonomy.clear(&session_ref);
    let resolved = next_panel_session(&mut frames, session_ref.as_str()).await;
    assert_eq!(resolved["attention"]["group"], "needsYou", "{resolved}");
    assert_eq!(
        resolved["state"], opened["state"],
        "the agent state did not move"
    );
    assert_eq!(
        state.agent_events.head(),
        sequence,
        "no agent reading was published"
    );
}

#[cfg(feature = "hub")]
#[tokio::test]
async fn a_handling_entry_ending_emits_an_overlaid_panel_session() {
    use ferryx_hub::supervisor::panel_contract::{ActionEntry, ActionKind};
    let session_id = format!("attention-handling-{}", uuid::Uuid::new_v4().simple());
    let (_backend, state) = pane(&session_id, CLAUDE_APPROVAL);
    let autonomy = refreshing_autonomy(&state).await;
    let session_ref = local_ref(&session_id);
    let mut frames = crate::hub_runtime::subscribe_panel_events();
    let sequence = state.agent_events.head();
    let entry = |live| ActionEntry {
        id: 0,
        incident_key: format!("recovery:{session_id}"),
        session_ref: Some(session_ref.clone()),
        kind: ActionKind::Retried,
        summary: "Retrying".into(),
        basis: "default rule".into(),
        evidence: Vec::new(),
        undo: None,
        live,
        created_at_ms: 1,
        updated_at_ms: observed_at_ms(),
    };

    autonomy
        .action_log()
        .upsert_incident(entry(true))
        .await
        .unwrap();
    let handled = next_panel_session(&mut frames, session_ref.as_str()).await;
    assert_eq!(
        handled["attention"]["axes"]["ownership"], "supervisor",
        "{handled}"
    );
    assert_eq!(handled["attention"]["group"], "seen", "{handled}");

    autonomy
        .action_log()
        .upsert_incident(entry(false))
        .await
        .unwrap();
    let ended = next_panel_session(&mut frames, session_ref.as_str()).await;
    assert_eq!(ended["attention"]["axes"]["ownership"], "owner", "{ended}");
    assert_eq!(ended["attention"]["group"], "needsYou", "{ended}");
    assert_eq!(
        ended["state"], handled["state"],
        "the agent state did not move"
    );
    assert_eq!(
        state.agent_events.head(),
        sequence,
        "no agent reading was published"
    );
}

#[test]
fn reason_prompt_question_wins_over_last_line_and_cause() {
    assert_eq!(
        session_reason(
            Some("Run the migration?"),
            Some("I wrote the plan"),
            Some("Waiting for input")
        )
        .as_deref(),
        Some("Run the migration?")
    );
}

#[test]
fn reason_falls_back_to_the_last_line_then_the_stop_cause() {
    assert_eq!(
        session_reason(None, Some("  All tests pass\n "), Some("Finished its turn")).as_deref(),
        Some("All tests pass")
    );
    assert_eq!(
        session_reason(Some("  "), None, Some("Finished its turn")).as_deref(),
        Some("Finished its turn")
    );
    assert_eq!(
        stop_cause(AgentControlState::Blocked, false, false),
        Some("Waiting for input")
    );
    assert_eq!(
        stop_cause(AgentControlState::Idle, false, true),
        Some("Finished its turn")
    );
    assert_eq!(
        stop_cause(AgentControlState::Working, true, false),
        Some("The agent exited in the middle of a turn")
    );
    assert_eq!(stop_cause(AgentControlState::Working, false, false), None);
    assert_eq!(
        session_reason(None, None, None),
        None,
        "nothing to say is null, never empty"
    );
}

#[test]
fn reason_is_one_line_capped_at_200_chars() {
    let long = format!("{}\nsecond line", "é".repeat(300));
    let reason = session_reason(Some(&long), None, None).expect("a reason");
    assert_eq!(reason.chars().count(), LAST_ASSISTANT_LINE_MAX_CHARS);
    assert!(!reason.contains('\n'));
}

#[test]
fn reason_screen_line_skips_rules_glyphs_and_empty_input_boxes() {
    let screen = "❯ build it\n⏺ Building the relay\n  Done.\n✻ Worked for 3s · done 4:04 PM\n────────\n> \n────────\n  ⏸ manual mode on\n";
    assert_eq!(last_screen_line(screen).as_deref(), Some("Done."));
    assert_eq!(last_screen_line("────\n\n"), None);
}

/// Every captured agent screen, with the line it must yield. Reviewed by hand against each
/// fixture: a `Some` is the last line of the agent's reply in the newest whole turn, and
/// every other screen (banners, tips, footers, status bars, model or path lines, token
/// counts, menus, spinners) is `None`, so its reason falls back to the stop cause.
fn golden_screens() -> Vec<(&'static str, &'static str, Option<&'static str>)> {
    macro_rules! golden {
        ($name:literal, $line:expr) => {
            (
                $name,
                include_str!(concat!(
                    "../../../ferryx-agent-detect/src/fixtures/screens/",
                    $name,
                    ".screen"
                )),
                $line,
            )
        };
    }
    vec![
            golden!("agy/approval-edit", None),
            golden!("agy/approval-long", None),
            golden!("agy/approval-narrow", None),
            golden!("agy/approval-read", None),
            golden!("agy/approval", None),
            golden!("agy/idle", None),
            golden!("agy/interrupted", None),
            golden!("agy/lc-idle", None),
            golden!("agy/lc-working", None),
            golden!("agy/question-multi-1", None),
            golden!("agy/question-multi-2", None),
            golden!("agy/question-narrow", None),
            golden!("agy/question", None),
            golden!("agy/resume", None),
            golden!("agy/trust", None),
            golden!("agy/working", None),
            golden!("aider/approval-add-file", None),
            golden!("aider/approval-gitignore-confirm", None),
            golden!("aider/approval-run-shell", None),
            golden!("aider/idle-after-turn", None),
            golden!("aider/idle", None),
            golden!("aider/login-wall", None),
            golden!("aider/working-commit-message", None),
            golden!("aider/working-waiting-spinner", None),
            golden!("claude/after-turn-idle", Some("plain ls.")),
            golden!("claude/approval", None),
            golden!("claude/done", Some("The serena MCP server failed to connect (timed out after 30s). It doesn't affect this ls command.")),
            golden!("claude/idle", None),
            golden!("claude/lc-working", None),
            golden!("claude/local1-idle", None),
            golden!("claude/local1-working", None),
            golden!("claude/resumed", Some("contains the current date: Thu Oct 22 16:04:12 KST 2026.")),
            golden!("claude/trust", None),
            golden!("claude/trust-legacy", None),
            golden!("claude/working", Some("contains the current date: Thu Oct 22 16:04:12 KST 2026.")),
            golden!("cline/after-turn-idle", None),
            golden!("cline/approval", None),
            golden!("cline/idle-after-turn", None),
            golden!("cline/idle", None),
            golden!("cline/lc-working", None),
            golden!("cline/resumed", None),
            golden!("cline/working", None),
            golden!("codex/after-turn-idle", Some("b.py")),
            golden!("codex/approval", None),
            golden!("codex/done", Some("Command completed successfully.")),
            golden!("codex/idle", None),
            golden!("codex/lc-working", None),
            golden!("codex/local1-working", None),
            golden!("codex/resumed", Some("Command completed successfully.")),
            golden!("codex/working", None),
            golden!("copilot/after-turn", None),
            golden!("copilot/approval", None),
            golden!("copilot/idle", None),
            golden!("copilot/local3-idle", None),
            golden!("copilot/local3-working", None),
            golden!("copilot/resumed", None),
            golden!("copilot/working-modelfail", None),
            golden!("copilot/working", None),
            golden!("crush/after-allow", None),
            golden!("crush/approval", None),
            golden!("crush/idle-after-turn", None),
            golden!("crush/idle", None),
            golden!("crush/resumed-session", None),
            golden!("crush/working", None),
            golden!("cursor-agent/live-approval", None),
            golden!("cursor-agent/live-idle", None),
            golden!("cursor-agent/live-running", None),
            golden!("cursor-agent/live-trust", None),
            golden!("cursor-agent/live-working", None),
            golden!("cursor-agent/live2-approval", None),
            golden!("cursor-agent/live2-trust", None),
            golden!("cursor-agent/login-required", None),
            golden!("droid/login-device-auth", None),
            golden!("droid/login-wall", None),
            golden!("gjc/after-answer", None),
            golden!("gjc/approval-ask", None),
            golden!("gjc/idle-after-turn", None),
            golden!("gjc/idle", None),
            golden!("gjc/working", None),
            golden!("grok/after-approve", None),
            golden!("grok/approval", None),
            golden!("grok/idle-after-turn", None),
            golden!("grok/idle", None),
            golden!("grok/login-wall", None),
            golden!("grok/resumed", None),
            golden!("grok/trust-folder", None),
            golden!("grok/working", None),
            golden!("kimi/idle", None),
            golden!("kimi/resume", None),
            golden!("kimi/working", None),
            golden!("maho/idle-after-background", None),
            golden!("maho/idle-narrow", None),
            golden!("maho/working", None),
            golden!("omp/approval", None),
            golden!("omp/idle-after-cancel-retry", None),
            golden!("omp/idle-after-interrupt", None),
            golden!("omp/idle-after-turn", None),
            golden!("omp/idle-no-model", None),
            golden!("omp/idle-resumed", None),
            golden!("omp/idle", None),
            golden!("omp/question-multi", None),
            golden!("omp/question-single", None),
            golden!("omp/working-2", None),
            golden!("omp/working", None),
            golden!("omo/session-takeover", None),
            golden!("opencode/approval", None),
            golden!("opencode/done", None),
            golden!("opencode/idle", None),
            golden!("opencode/lc-approval", None),
            golden!("opencode/lc-working", None),
            golden!("opencode/local1-working", None),
            golden!("opencode/resumed", None),
            golden!("opencode/working", None),
            golden!("pi/approval", None),
            golden!("pi/done", None),
            golden!("pi/idle", None),
            golden!("pi/lc-idle-no-model", None),
            golden!("pi/local1-idle", None),
            golden!("pi/resumed", None),
            golden!("pi/working", None),
        ]
}

#[test]
fn reason_screen_line_matches_the_reviewed_line_of_every_agent_fixture() {
    let golden = golden_screens();
    let on_disk = std::fs::read_dir(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ferryx-agent-detect/src/fixtures/screens"
    ))
    .expect("the fixture directory")
    .flat_map(|agent| std::fs::read_dir(agent.expect("an agent dir").path()).expect("its screens"))
    .filter(|file| {
        file.as_ref()
            .is_ok_and(|file| file.path().extension().is_some_and(|ext| ext == "screen"))
    })
    .count();
    assert_eq!(
        golden.len(),
        on_disk,
        "every fixture screen has a reviewed row"
    );
    const CHROME: &[&str] = &[
        "for shortcuts",
        "mode on",
        "esc to",
        "ctrl+",
        "shift+tab",
        "Tip:",
        "warnings",
        "tok/s",
        "context:",
        "(1x)",
        "128K",
        "Type your message",
        "/model",
        "/private/",
        "Changelog",
        "Working (",
        "Thinking",
    ];
    let mut wrong = Vec::new();
    for (name, screen, expected) in &golden {
        let line = last_screen_line(screen);
        if line.as_deref() != *expected {
            wrong.push(format!("{name}: got {line:?}, want {expected:?}"));
        }
        if let Some(line) = &line {
            assert!(
                screen.lines().any(|row| row.contains(line.as_str())),
                "{name}: {line:?} is on the screen"
            );
            for chrome in CHROME {
                assert!(
                    !line.contains(chrome),
                    "{name}: chrome {chrome:?} was taken: {line:?}"
                );
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} fixtures differ:\n{}",
        wrong.len(),
        golden.len(),
        wrong.join("\n")
    );
    assert!(
        golden.iter().any(|(_, _, line)| line.is_some()),
        "the table has transcript lines"
    );
}

#[test]
fn reason_screen_line_ignores_quotes_and_needs_the_newest_turn() {
    let quoted = "❯ check the doc\n⏺ It says:\n  > keep the relay\n  So the relay stays.\n✻ Worked for 3s · done 4:04 PM\n";
    assert_eq!(
        last_screen_line(quoted).as_deref(),
        Some("So the relay stays."),
        "an indented > is a quote, not the input"
    );
    let newer =
        "❯ first\n⏺ First reply.\n✻ Worked for 3s · done 4:04 PM\n❯ second\n⏺ Thinking about it\n";
    assert_eq!(
        last_screen_line(newer),
        None,
        "a newer turn without its timing line has no finished reply"
    );
    assert_eq!(
        last_screen_line("⏺ A reply with no user turn above it\n✻ done 4:04 PM\n"),
        None
    );
}

#[test]
fn reason_with_nothing_above_the_input_box_falls_to_the_stop_cause() {
    let screen = "\n\n────────\n❯ \n────────\n  ⏸ manual mode on · ? for shortcuts\n";
    assert_eq!(last_screen_line(screen), None);
    let codex = "  4:08 PM\n\n› Ask Codex to do anything\n\n  GPT-5.6-Luna medium · /tmp/x\n";
    assert_eq!(
        last_screen_line(codex),
        None,
        "a timing line alone is not the agent's line"
    );
    let cause = stop_cause(AgentControlState::Idle, false, true);
    assert_eq!(
        session_reason(None, last_screen_line(screen).as_deref(), cause).as_deref(),
        Some("Finished its turn")
    );
}

#[tokio::test]
async fn reason_of_a_pane_with_a_question_is_the_question() {
    let session_id = "agent-control-reason-prompt";
    let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.to_string(),
        },
    )
    .await
    .expect("read");
    let session = &read["session"];
    let pending = &session["pending"];
    let question = pending["question"]
        .as_str()
        .filter(|q| !q.trim().is_empty())
        .or(pending["title"].as_str())
        .expect("a prompt");
    assert_eq!(
        session["reason"].as_str(),
        session_reason(Some(question), None, None).as_deref(),
        "{read}"
    );
    assert!(
        session["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()),
        "{read}"
    );
}

#[tokio::test]
async fn reason_of_a_session_without_a_transcript_uses_the_screen_line() {
    let session_id = "agent-control-reason-screen";
    let (_backend, state) = pane(session_id, CLAUDE_TURN);
    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.to_string(),
        },
    )
    .await
    .expect("read");
    let session = &read["session"];
    assert!(session["agent"].is_string(), "an agent is detected: {read}");
    assert!(session["pending"].is_null(), "{read}");
    assert!(session["lastAssistantLine"].is_null(), "{read}");
    assert_eq!(session["reason"], "It has README.md and src.", "{read}");
}

#[tokio::test]
async fn reason_of_a_plain_shell_pane_is_null_not_empty() {
    let session_id = "agent-control-reason-shell";
    let (_backend, state) = pane(session_id, "$ ls\nREADME.md\n$ ");
    let listed = handle(&state, AgentControlOp::List).await.expect("list");
    let entry = &listed["sessions"][0];
    assert!(entry["agent"].is_null(), "{listed}");
    assert!(
        entry.get("reason").is_some_and(serde_json::Value::is_null),
        "{listed}"
    );
    let fleet = ferryx_hub_proto::fleet::merge_sessions(
        &std::collections::HashMap::new(),
        &[ferryx_hub_proto::fleet::InventoryEntry {
            host_id: "h".into(),
            sessions: vec![entry.clone()],
            error: None,
            stale: false,
        }],
        1,
    );
    assert_eq!(fleet[0].reason, None);
}

#[tokio::test]
async fn a_mutation_path_observation_never_reads_the_history_store() {
    let session_id = "agent-control-no-line-on-mutation";
    let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
    let plain = observe(&state, session_id).await.expect("observe");
    assert!(
        plain.entry.get("lastAssistantLine").is_none(),
        "{}",
        plain.entry
    );
    let with_line = observe_with_line(&state, session_id)
        .await
        .expect("observe with line");
    assert!(
        with_line.entry.get("lastAssistantLine").is_some(),
        "{}",
        with_line.entry
    );
    for entry in [&plain.entry, &with_line.entry] {
        assert!(
            entry["observedAt"].as_i64().is_some_and(|at| at > 0),
            "{entry}"
        );
    }
}

const CLAUDE_APPROVAL: &str =
    include_str!("../../../ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen");
/// A finished Claude turn that fits the 100x30 test pane whole: user echo, reply, timing line,
/// input box and footer.
const CLAUDE_TURN: &str = "❯ list it\n\n⏺ Listed the directory.\n  It has README.md and src.\n\n✻ Baked for 4s · done 4:03 PM\n\n\n────────────────────────────────────────\n❯\n────────────────────────────────────────\n  ⏸ manual mode on · ? for shortcuts · ← for agents\n";

/// One pane showing a fixed screen; every write and every signal it is handed is recorded.
/// A pane built with `moved` frames redraws its menu highlight as the arrow keys land.
struct FixedPane {
    session_id: String,
    screen: Vec<u8>,
    /// The screen once the highlight is `k + 1` rows down, as a live agent's menu redraws it.
    moved: Vec<Vec<u8>>,
    writes: std::sync::Mutex<Vec<Vec<u8>>>,
    /// Every write as it is handed over, so a test can wait on a specific one.
    written: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    signals: std::sync::Mutex<Vec<crate::terminal::TerminalSignal>>,
    fail_writes: std::sync::atomic::AtomicBool,
    write_attempts: std::sync::atomic::AtomicUsize,
}

impl crate::remote::backend::RemoteSessionBackend for FixedPane {
    fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        Box::pin(async move { vec![self.session_id.clone()] })
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        Box::pin(async move {
            if session_id != self.session_id {
                return Err("unknown session".to_string());
            }
            Ok(RemoteSessionDetails {
                session_id: self.session_id.clone(),
                workspace_id: None,
                worktree_label: None,
                worktree_path: None,
                running: true,
                cols: 100,
                rows: 30,
                hub_owned: false,
            })
        })
    }
    fn attach_with_sequence<'a>(
        &'a self,
        _session_id: &'a str,
        _after_sequence: Option<u64>,
    ) -> futures_util::future::BoxFuture<'a, Result<crate::terminal::SessionAttachment, String>>
    {
        Box::pin(async move {
            let (sender, receiver) = tokio::sync::broadcast::channel(1);
            std::mem::forget(sender);
            let writes = self.writes.lock().expect("writes");
            let screen =
                crate::test_support::screen_after_moves(&self.screen, &self.moved, &writes);
            Ok(crate::terminal::SessionAttachment {
                snapshot: crate::terminal::AttachmentSnapshot {
                    session_id: self.session_id.clone(),
                    history_start_sequence: Some(1),
                    history_end_sequence: Some(crate::test_support::pane_end_sequence(&writes)),
                    history: screen.clone(),
                    history_segments: vec![crate::terminal::HistorySegment {
                        cols: Some(100),
                        rows: Some(30),
                        bytes: screen,
                    }],
                    gap: None,
                    history_incomplete: false,
                },
                receiver,
            })
        })
    }
    fn write_input<'a>(
        &'a self,
        _session_id: &'a str,
        data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.write_attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async { Err("the write failed".to_string()) });
        }
        self.writes.lock().expect("writes").push(data.to_vec());
        if let Some(written) = &self.written {
            let _ = written.send(data.to_vec());
        }
        Box::pin(async { Ok(()) })
    }
    fn resize<'a>(
        &'a self,
        _session_id: &'a str,
        _cols: u16,
        _rows: u16,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("this pane never resizes".to_string()) })
    }
    fn signal<'a>(
        &'a self,
        _session_id: &'a str,
        signal: crate::terminal::TerminalSignal,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.signals.lock().expect("signals").push(signal);
        Box::pin(async { Ok(()) })
    }
}

/// A pane whose menu highlight follows the arrow keys written to it: `moved[k]` is the screen
/// once the highlight is `k + 1` rows down (see `test_support::highlight_moved_down`).
fn moving_pane_backend(
    session_id: &str,
    screen: &str,
    moved: Vec<String>,
) -> (
    Arc<FixedPane>,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let pane_bytes = |screen: &str| screen.trim_end().replace('\n', "\r\n").into_bytes();
    let (written, writes) = tokio::sync::mpsc::unbounded_channel();
    let backend = Arc::new(FixedPane {
        session_id: session_id.to_string(),
        screen: pane_bytes(screen),
        moved: moved
            .iter()
            .map(|frame| pane_bytes(frame.as_str()))
            .collect(),
        writes: std::sync::Mutex::new(Vec::new()),
        written: Some(written),
        signals: std::sync::Mutex::new(Vec::new()),
        fail_writes: std::sync::atomic::AtomicBool::new(false),
        write_attempts: std::sync::atomic::AtomicUsize::new(0),
    });
    (backend, writes)
}

fn gateway_over(
    backend: &Arc<FixedPane>,
    services: Option<Arc<crate::daemon::MachineServices>>,
) -> Arc<RemoteGatewayState> {
    let mut state = RemoteGatewayState::new_with_backend(
        Arc::clone(backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    );
    state.machine_services = services;
    Arc::new(state)
}

fn pane(session_id: &str, screen: &str) -> (Arc<FixedPane>, Arc<RemoteGatewayState>) {
    moving_pane(session_id, screen, Vec::new())
}

fn moving_pane(
    session_id: &str,
    screen: &str,
    moved: Vec<String>,
) -> (Arc<FixedPane>, Arc<RemoteGatewayState>) {
    let (backend, _writes) = moving_pane_backend(session_id, screen, moved);
    let state = gateway_over(&backend, None);
    (backend, state)
}

/// The pending prompt a read reports, and the revision it was read from.
async fn pending_prompt(state: &Arc<RemoteGatewayState>, session_id: &str) -> (String, String) {
    let read = handle(
        state,
        AgentControlOp::Read {
            session_id: session_id.to_string(),
        },
    )
    .await
    .expect("read");
    let session = &read["session"];
    assert_eq!(session["agent"], "claude", "{read}");
    assert_eq!(session["state"], "blocked", "{read}");
    assert_eq!(session["stateSource"], "screen", "{read}");
    let prompt_id = session["pending"]["id"]
        .as_str()
        .expect("a pending prompt")
        .to_string();
    let revision = session["screenRevision"]
        .as_str()
        .expect("a screen revision")
        .to_string();
    (prompt_id, revision)
}

fn answer(
    session_id: &str,
    prompt_id: &str,
    revision: &str,
    request_id: Option<&str>,
) -> AgentControlOp {
    AgentControlOp::Answer {
        session_id: session_id.to_string(),
        prompt_id: prompt_id.to_string(),
        screen_revision: revision.to_string(),
        answer: ReferencePromptAnswer {
            option_index: Some(0),
            ..Default::default()
        },
        request_id: request_id.map(str::to_string),
    }
}

/// The same question asked another time: a card the pane is not showing.
fn another_occurrence(prompt_id: &str) -> String {
    reference_prompts::reference_prompt_public_id(prompt_id, 7)
}

#[tokio::test]
async fn an_answer_to_the_prompt_on_the_screen_is_typed() {
    let session_id = "agent-control-answer-ok";
    let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
    let (prompt_id, revision) = pending_prompt(&state, session_id).await;

    let result = handle(&state, answer(session_id, &prompt_id, &revision, None))
        .await
        .expect("the answer is accepted");

    assert_eq!(result["receipt"]["stage"], "accepted", "{result}");
    assert!(
        !backend.writes.lock().expect("writes").is_empty(),
        "an accepted answer typed its keys"
    );
    let replay = handle(
        &state,
        answer(
            session_id,
            &prompt_id,
            &revision,
            Some("agent-control-answer-replay"),
        ),
    )
    .await
    .expect_err("a card is answered once");
    assert_eq!(
        replay.code,
        ScopeErrorCode::RequestConflict,
        "{}",
        replay.message
    );
}

#[tokio::test]
async fn an_answer_for_another_card_types_nothing() {
    let session_id = "agent-control-answer-stale";
    let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
    let (prompt_id, revision) = pending_prompt(&state, session_id).await;

    let error = handle(
        &state,
        answer(session_id, &another_occurrence(&prompt_id), &revision, None),
    )
    .await
    .expect_err("a card the pane no longer shows is refused");

    assert_eq!(
        error.code,
        ScopeErrorCode::RequestConflict,
        "{}",
        error.message
    );
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "a refused answer typed nothing"
    );
}

#[tokio::test]
async fn a_pane_no_prompt_reader_knows_cannot_be_answered() {
    let session_id = "agent-control-answer-shell";
    let (backend, state) = pane(session_id, "$ ");

    let error = handle(&state, answer(session_id, "any", "any", None))
        .await
        .expect_err("no reader knows a shell");

    assert_eq!(error.code, ScopeErrorCode::Unsupported, "{}", error.message);
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "nothing was typed"
    );
}

/// A shell pane whose gateway has a companion store in a temp dir.
fn team_pane(session_id: &str) -> (Arc<FixedPane>, Arc<RemoteGatewayState>, tempfile::TempDir) {
    let (backend, state) = pane(session_id, "$ ");
    let dir = tempfile::tempdir().expect("temp dir");
    use_team_machine_store_for_test(&state, dir.path().join(TEAM_MACHINE_STATE_FILE));
    (backend, state, dir)
}

#[tokio::test]
async fn an_ask_opens_an_inbox_report_and_its_answer_is_mailed_not_typed_now() {
    use crate::agent_control::{AskPayload, InboxAnswerPayload};
    let session_id = "team-ask";
    let (backend, state, _dir) = team_pane(session_id);
    let asked = handle(
        &state,
        AgentControlOp::Ask(AskPayload {
            request_id: "ask-1".into(),
            session_id: session_id.into(),
            question: "Ship it?".into(),
            options: vec!["yes".into(), "no".into()],
            expires_at_ms: None,
            hold: Default::default(),
            deliver_to_session: false,
            expected_conversation_id: None,
        }),
    )
    .await
    .expect("the ask opens");
    let item_id = asked["inbox"]["itemId"]
        .as_str()
        .expect("an item id")
        .to_string();
    let team = team_machine(&state).await.expect("the team machine");
    assert_eq!(
        team.open_asks.lock().get(session_id).copied(),
        Some(InboxDemand::NonBlocking)
    );

    let answered = handle(
        &state,
        AgentControlOp::InboxAnswer(InboxAnswerPayload {
            request_id: "answer-1".into(),
            ask_id: item_id.clone(),
            answer: String::new(),
            option_index: Some(0),
            sealed_payload: None,
        }),
    )
    .await
    .expect("the answer is recorded");
    assert_eq!(answered["inbox"]["status"], "answered", "{answered}");
    assert!(
        !answered["delivery"].is_null(),
        "a non-blocking answer becomes mail: {answered}"
    );
    assert!(team.open_asks.lock().get(session_id).is_none());
    let row = team
        .worker
        .store()
        .get(&format!("inbox-mail:{item_id}"))
        .expect("read")
        .expect("one mail row");
    assert!(
        row.text.ends_with(&format!("({item_id}): yes")),
        "{}",
        row.text
    );
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "a pane never read idle is not typed into"
    );
}

/// The inbox item id `request_id` opens (the inbox derives it from the request id).
fn inbox_item_id(request_id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("inbox-v1:{:x}", Sha256::digest(request_id.as_bytes()))
}

/// Waits for the inbox signal of one item: its ask was opened (or otherwise changed).
async fn inbox_changed(changes: &mut tokio::sync::watch::Receiver<()>) {
    tokio::time::timeout(std::time::Duration::from_secs(10), changes.changed())
        .await
        .expect("the inbox item changes in time")
        .expect("the inbox signal stays open");
}

fn ask_payload(
    request_id: &str,
    session_id: &str,
    options: &[&str],
) -> ferryx_agent_control_proto::AskPayload {
    ferryx_agent_control_proto::AskPayload {
        request_id: request_id.into(),
        session_id: session_id.into(),
        question: "Deploy now?".into(),
        options: options.iter().map(|option| option.to_string()).collect(),
        expires_at_ms: None,
        hold: Default::default(),
        deliver_to_session: false,
        expected_conversation_id: None,
    }
}

#[tokio::test]
async fn team_ask_blocking_question_holds_and_returns_answer_and_honors_replace_key() {
    use crate::agent_control::{AskHold, InboxAnswerPayload};
    let session_id = "team-ask-held";
    let (backend, state, _dir) = team_pane(session_id);
    let team = team_machine(&state).await.expect("the team machine");
    let (first_id, second_id) = (inbox_item_id("ask-held-1"), inbox_item_id("ask-held-2"));
    let mut first_changes = team.inbox.subscribe(&first_id);
    let mut second_changes = team.inbox.subscribe(&second_id);
    let held = |request_id: &str| {
        let state = Arc::clone(&state);
        let payload = ask_payload(request_id, session_id, &["yes", "no"]);
        let hold = AskHold {
            blocking: true,
            replace_key: Some("deploy".into()),
            secret_request: None,
        };
        tokio::spawn(async move { team_ask(&state, payload, hold).await })
    };

    let first = held("ask-held-1");
    inbox_changed(&mut first_changes).await;
    let second = held("ask-held-2");
    inbox_changed(&mut second_changes).await;
    let replaced = first
        .await
        .expect("the first ask task")
        .expect_err("a replaced ask releases its caller");
    assert_eq!(
        replaced.code,
        ScopeErrorCode::RequestConflict,
        "{}",
        replaced.message
    );
    assert!(
        replaced.message.contains(&second_id),
        "the caller learns which ask replaced it: {}",
        replaced.message
    );

    let answered = handle(
        &state,
        AgentControlOp::InboxAnswer(InboxAnswerPayload {
            request_id: "answer-held".into(),
            ask_id: second_id.clone(),
            answer: String::new(),
            option_index: Some(1),
            sealed_payload: None,
        }),
    )
    .await
    .expect("the answer is recorded");
    assert!(
        answered["delivery"].is_null(),
        "a held caller gets the answer, not the mailbox: {answered}"
    );

    let reply = second
        .await
        .expect("the second ask task")
        .expect("the held ask returns its answer");
    assert_eq!(reply["inbox"]["itemId"], second_id.as_str(), "{reply}");
    assert_eq!(reply["inbox"]["status"], "answered", "{reply}");
    assert_eq!(reply["inbox"]["answer"], "no", "{reply}");
    assert_eq!(reply["inbox"]["selectedOption"], 1, "{reply}");
    assert!(team
        .worker
        .store()
        .get(&format!("inbox-mail:{second_id}"))
        .expect("read")
        .is_none());
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "an ask types nothing into the pane"
    );
}

#[tokio::test]
async fn team_ask_blocking_secret_request_returns_sealed_envelope_and_refuses_no_wait() {
    use crate::agent_control::inbox::{AnswerPayload, SealedSecretEnvelope};
    use crate::agent_control::secret_seal::{self, RecipientKey};
    use crate::agent_control::{AskHold, AskSecretRequest, InboxAnswerPayload};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    const MACHINE: [u8; 32] = [7; 32];
    let session_id = "team-ask-secret";
    let (backend, state, _dir) = team_pane(session_id);
    let team = team_machine(&state).await.expect("the team machine");
    let key = RecipientKey::generate();
    let secret_hold = |blocking: bool| AskHold {
        blocking,
        replace_key: None,
        secret_request: Some(AskSecretRequest {
            secret_name: "GITHUB_TOKEN".into(),
            ephemeral_pubkey_b64: key.public_b64(),
            machine_attach_pubkey_b64: STANDARD.encode(MACHINE),
        }),
    };

    let refused = team_ask(
        &state,
        ask_payload("ask-secret-no-wait", session_id, &[]),
        secret_hold(false),
    )
    .await
    .expect_err("a secret request that would not wait is refused");
    assert_eq!(
        refused.code,
        ScopeErrorCode::InvalidRequest,
        "{}",
        refused.message
    );

    let item_id = inbox_item_id("ask-secret-1");
    let mut changes = team.inbox.subscribe(&item_id);
    let held = {
        let state = Arc::clone(&state);
        let hold = secret_hold(true);
        tokio::spawn(async move {
            team_ask(&state, ask_payload("ask-secret-1", session_id, &[]), hold).await
        })
    };
    inbox_changed(&mut changes).await;

    let plaintext = handle(
        &state,
        AgentControlOp::InboxAnswer(InboxAnswerPayload {
            request_id: "answer-plain".into(),
            ask_id: item_id.clone(),
            answer: "hunter2".into(),
            option_index: None,
            sealed_payload: None,
        }),
    )
    .await
    .expect_err("plaintext never answers a secret request");
    assert_eq!(
        plaintext.code,
        ScopeErrorCode::InvalidRequest,
        "{}",
        plaintext.message
    );

    let sealed = secret_seal::seal(
        &MACHINE,
        &item_id,
        "GITHUB_TOKEN",
        &key.public_bytes(),
        b"s3cr3t",
    )
    .expect("seal");
    let item = {
        let inbox = team.inbox.clone();
        let id = item_id.clone();
        team_blocking(move || inbox.get(&id).map_err(inbox_scope_error))
            .await
            .expect("the open item")
    };
    let answer = AnswerPayload {
        answer: None,
        sealed_payload: Some(sealed.clone()),
    };
    let answered = record_inbox_answer(&state, &team, item, "answer-sealed".into(), answer)
        .await
        .expect("the sealed answer is recorded");
    assert!(
        answered["delivery"].is_null(),
        "a secret answer is never mail: {answered}"
    );

    let reply = held
        .await
        .expect("the ask task")
        .expect("the held ask returns the sealed envelope");
    assert_eq!(reply["inbox"]["status"], "answered", "{reply}");
    assert!(
        reply["inbox"].get("answer").is_none(),
        "no plaintext field: {reply}"
    );
    assert!(
        !reply.to_string().contains("s3cr3t"),
        "the reply carries only ciphertext"
    );
    let envelope: SealedSecretEnvelope =
        serde_json::from_value(reply["inbox"]["sealedPayload"].clone()).expect("a sealed envelope");
    assert!(
        envelope == sealed,
        "the responder's envelope is returned unchanged"
    );
    let opened =
        secret_seal::open(&envelope, &MACHINE, &item_id, "GITHUB_TOKEN", &key).expect("it opens");
    assert_eq!(opened.as_slice(), b"s3cr3t");
    assert!(team
        .worker
        .store()
        .get(&format!("inbox-mail:{item_id}"))
        .expect("read")
        .is_none());
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "a secret ask types nothing into the pane"
    );
}

#[tokio::test]
async fn a_stale_triage_undo_is_a_request_conflict_and_the_mark_persists() {
    use crate::agent_control::{TriagePayload, TriageState};
    let session_id = "team-triage";
    let (_backend, state, dir) = team_pane(session_id);
    let triage = |request_id: &str, state: TriageState, revision: u64| {
        AgentControlOp::Triage(TriagePayload {
            request_id: request_id.into(),
            session_id: session_id.into(),
            state,
            snooze_until_ms: None,
            expected_episode: None,
            expected_revision: Some(revision),
        })
    };
    let done = handle(&state, triage("done-1", TriageState::Done, 0))
        .await
        .expect("done");
    assert_eq!(done["session"]["triage"]["state"], "done", "{done}");
    assert_eq!(done["session"]["triage"]["triageRevision"], 1, "{done}");

    let stale = handle(&state, triage("undo-stale", TriageState::Open, 0))
        .await
        .expect_err("a stale undo");
    assert_eq!(
        stale.code,
        ScopeErrorCode::RequestConflict,
        "{}",
        stale.message
    );
    assert_eq!(
        state.agent_events.triage(session_id).state(),
        TriageState::Done,
        "a refused undo changed nothing"
    );

    let undone = handle(&state, triage("undo-1", TriageState::Open, 1))
        .await
        .expect("undo");
    assert_eq!(undone["session"]["triage"]["state"], "open", "{undone}");
    let stored = crate::remote::companion_state::CompanionStateStore::open(
        dir.path().join(TEAM_MACHINE_STATE_FILE),
    )
    .expect("store")
    .snapshot()
    .expect("snapshot");
    let mark = &stored.session_triage[session_id];
    assert_eq!((mark.revision, mark.settled_at_ms), (2, None));
}

/// R2A-1: the supervisor's steer (and "send now") as `DaemonBridge` sends it, through the daemon's
/// own dispatch, send queue and dispatcher, into an agent that is working on a turn: the text is
/// typed into that turn at once and the interrupt key is never pressed, so the running turn goes
/// on and both messages get an answer.
#[tokio::test]
async fn a_supervisor_steer_types_into_the_working_turn_without_the_interrupt_key() {
    let session_id = "team-steer";
    let (backend, state, _dir) = team_pane(session_id);
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    let steered = handle(
        &state,
        ferryx_hub_runtime::hub_runtime::bridge::steer_request(
            session_id,
            "steer-1",
            "also check the docs",
            None,
        ),
    )
    .await
    .expect("the steer is accepted");
    assert_eq!(steered["delivery"]["state"], "sent", "{steered}");
    let writes = backend.writes.lock().expect("writes").clone();
    assert!(
        writes
            .iter()
            .all(|write| write.as_slice() != b"\x1b" && !write.contains(&0x03)),
        "no interrupt key reaches a working turn: {writes:?}"
    );
    let typed = String::from_utf8_lossy(&writes.concat()).into_owned();
    assert!(typed.contains("also check the docs"), "{typed:?}");
    assert!(backend.signals.lock().expect("signals").is_empty());
}

/// R2A-1: a steer never types over an open prompt, and the daemon does not keep it to type it
/// later into whatever the pane does then: it fails with the reason, typing nothing, and the hub's
/// ordinary hand-over of the same message later is taken, not refused as a conflict.
#[tokio::test]
async fn a_supervisor_steer_into_an_open_prompt_is_handed_back_with_the_reason() {
    use crate::agent_control::SendMode;
    let session_id = "team-steer-prompt";
    let (backend, state, _dir) = team_pane(session_id);
    state.agent_events.publish(events::ObservationDraft {
        prompt_id: Some("permission".into()),
        ..reading(
            session_id,
            AgentControlState::Blocked,
            AgentStateSource::Provider,
        )
    });
    let steered = handle(
        &state,
        ferryx_hub_runtime::hub_runtime::bridge::steer_request(
            session_id,
            "steer-2",
            "also check the docs",
            None,
        ),
    )
    .await
    .expect("the steer is answered");
    assert_eq!(steered["delivery"]["state"], "failed", "{steered}");
    assert_eq!(steered["delivery"]["code"], "PROMPT_OPEN", "{steered}");
    assert!(backend.writes.lock().expect("writes").is_empty());

    let handed = handle(
        &state,
        ferryx_hub_runtime::hub_runtime::bridge::pane_send_request(
            session_id,
            "steer-2",
            "also check the docs",
            None,
            SendMode::AfterTurn,
        ),
    )
    .await
    .expect("the same message is taken as an ordinary hand-over");
    assert_eq!(handed["delivery"]["state"], "queued", "{handed}");
    assert!(backend.writes.lock().expect("writes").is_empty());
}

#[tokio::test]
async fn a_scheduled_send_to_a_busy_pane_queues_and_types_nothing() {
    use crate::agent_control::{ClearUnknownDraftPayload, ScheduledSendPayload, SendMode};
    let session_id = "team-send";
    let (backend, state, _dir) = team_pane(session_id);
    let queued = handle(
        &state,
        AgentControlOp::ScheduledSend(ScheduledSendPayload {
            request_id: "send-1".into(),
            session_id: session_id.into(),
            text: "run the tests".into(),
            mode: SendMode::AfterTurn,
            expected_conversation_id: None,
            receipt: false,
        }),
    )
    .await
    .expect("the send is queued");
    assert_eq!(queued["requestId"], "send-1", "{queued}");
    assert!(!queued["delivery"].is_null(), "{queued}");
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "a pane never read idle is not typed into"
    );

    let cleared = handle(
        &state,
        AgentControlOp::ClearUnknownDraft(ClearUnknownDraftPayload {
            request_id: "clear-1".into(),
            session_id: session_id.into(),
            draft_request_id: "never-sent".into(),
        }),
    )
    .await
    .expect("clearing types nothing");
    assert_eq!(cleared["cleared"], true, "{cleared}");
    assert!(backend.writes.lock().expect("writes").is_empty());
}

/// The daemon's own send dispatcher, with its `mutation.failed` events handed to the test.
struct RecordingDispatcher {
    inner: DaemonSendDispatcher,
    failed:
        tokio::sync::mpsc::UnboundedSender<crate::remote::machine_protocol::MutationFailedEvent>,
}

impl crate::agent_control::send_queue::SendDispatcher for RecordingDispatcher {
    fn deliver(
        &self,
        row: crate::agent_control::send_queue::QueuedSend,
    ) -> futures_util::future::BoxFuture<'static, crate::agent_control::send_queue::DispatchOutcome>
    {
        crate::agent_control::send_queue::SendDispatcher::deliver(&self.inner, row)
    }

    fn interrupt(
        &self,
        session_id: String,
        request_id: String,
    ) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
        crate::agent_control::send_queue::SendDispatcher::interrupt(
            &self.inner,
            session_id,
            request_id,
        )
    }

    fn draft_hold(
        &self,
        session_id: &str,
    ) -> Option<crate::agent_control::send_queue::QueueReason> {
        crate::agent_control::send_queue::SendDispatcher::draft_hold(&self.inner, session_id)
    }

    fn alive(&self, session_id: String) -> futures_util::future::BoxFuture<'static, bool> {
        crate::agent_control::send_queue::SendDispatcher::alive(&self.inner, session_id)
    }

    fn occupant(
        &self,
        session_id: &str,
        named_registry: Option<&str>,
    ) -> ferryx_agent_control::delivery::PaneOccupant {
        crate::agent_control::send_queue::SendDispatcher::occupant(
            &self.inner,
            session_id,
            named_registry,
        )
    }

    fn mutation_failed(&self, event: crate::remote::machine_protocol::MutationFailedEvent) {
        let _ = self.failed.send(event);
    }
}

/// Queues a paired device's send to a pane that never read idle, lets `withdraw` take the
/// device's authority away, then makes the pane ready: the drain must refuse the row before
/// its first byte, fail it `UNAUTHORIZED` and tell clients, and audit it under the device.
async fn a_withdrawn_sender_is_refused_at_drain(
    session_id: &str,
    expected_audit_code: &str,
    withdraw: impl FnOnce(&RemoteGatewayState, &str),
) {
    use crate::agent_control::send_queue::{
        SendDispatcher, SendQueueStore, SendQueueWorker, SendStatus, UNAUTHORIZED,
    };
    use crate::agent_control::{ScheduledSendPayload, SendMode};
    let (backend, state) = pane(session_id, "$ ");
    state
        .set_agent_control(true, Vec::new())
        .expect("enable in memory");
    let pin = state
        .auth_manager
        .issue_test_grant(
            crate::remote::auth::DevicePermission::Control,
            crate::remote::auth::DeviceAccessScope::Machine,
        )
        .expect("machine control pin");
    let (_token, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "hub")
        .expect("exchange");
    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(
        crate::remote::companion_state::CompanionStateStore::open(
            dir.path().join(TEAM_MACHINE_STATE_FILE),
        )
        .expect("store"),
    );
    let (failed, mut failures) = tokio::sync::mpsc::unbounded_channel();
    let dispatcher: Arc<dyn SendDispatcher> = Arc::new(RecordingDispatcher {
        inner: DaemonSendDispatcher {
            state: Arc::downgrade(&state),
        },
        failed,
    });
    let worker = SendQueueWorker::new(
        SendQueueStore::new(store),
        None,
        Arc::clone(&state.agent_events),
        dispatcher,
        Arc::new(|| reference_input::SystemReferenceClock.now_ms()),
    );
    let queued = worker
        .submit(
            ScheduledSendPayload {
                request_id: "late-1".into(),
                session_id: session_id.into(),
                text: "run the tests".into(),
                mode: SendMode::AfterTurn,
                expected_conversation_id: None,
                receipt: false,
            },
            Some(device.id.clone()),
        )
        .await
        .expect("the send is queued");
    assert!(
        matches!(queued.status, SendStatus::Queued { .. }),
        "a pane never read idle holds the send"
    );
    assert_eq!(
        queued.submitted_by_device_id.as_deref(),
        Some(device.id.as_str())
    );

    withdraw(&*state, &device.id);
    // Ready before the worker starts, so its startup drain is the drain under test: the agent
    // reports itself idle (a screen this gateway cannot see the process of counts only once it
    // stayed quiet, `UNVERIFIED_BOOT_QUIET`).
    crate::test_support::read_as_idle_agent(&state.agent_events, session_id);
    tokio::spawn(Arc::clone(&worker).run());
    let event = tokio::time::timeout(std::time::Duration::from_secs(10), failures.recv())
        .await
        .expect("the drain settles the row")
        .expect("a mutation.failed event");
    assert_eq!(
        (
            event.request_id.as_str(),
            event.kind.as_str(),
            event.code.as_str()
        ),
        ("late-1", "scheduledSend", UNAUTHORIZED)
    );
    let row = worker
        .store()
        .get("late-1")
        .expect("read")
        .expect("the row");
    assert!(matches!(row.status, SendStatus::Failed { ref code, .. } if code == UNAUTHORIZED));
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "zero bytes typed"
    );
    assert!(backend.writes.lock().expect("writes").is_empty());
    let audit = state.agent_control_audit.recent();
    let record = audit.last().expect("the refused delivery is audited");
    assert_eq!(
        (record.device_id.as_str(), record.code.as_str()),
        (device.id.as_str(), expected_audit_code)
    );
}

#[tokio::test]
async fn a_scheduled_send_is_refused_at_drain_once_agent_control_is_off() {
    a_withdrawn_sender_is_refused_at_drain(
        "team-send-switch-off",
        "FORBIDDEN",
        |state, _device_id| {
            state
                .set_agent_control(false, Vec::new())
                .expect("disable in memory");
        },
    )
    .await;
}

#[tokio::test]
async fn a_scheduled_send_is_refused_at_drain_once_its_device_is_revoked() {
    a_withdrawn_sender_is_refused_at_drain(
        "team-send-revoked",
        "UNAUTHORIZED",
        |state, device_id| {
            assert!(state.auth_manager.revoke_device(device_id).expect("revoke"));
        },
    )
    .await;
}

#[tokio::test]
async fn stop_presses_the_interrupt_key_and_never_signals() {
    let session_id = "agent-control-stop";
    let (backend, state) = pane(session_id, CLAUDE_APPROVAL);

    handle(
        &state,
        AgentControlOp::Stop {
            session_id: session_id.to_string(),
            request_id: None,
        },
    )
    .await
    .expect("stop is accepted");

    assert_eq!(
        backend.writes.lock().expect("writes").clone(),
        vec![b"\x1b".to_vec()]
    );
    assert!(
        backend.signals.lock().expect("signals").is_empty(),
        "stop must never signal the process"
    );
    assert!(backend
        .list_sessions()
        .await
        .contains(&session_id.to_string()));
}

#[tokio::test]
async fn a_person_who_just_typed_blocks_supervisor_input() {
    let session_id = "agent-control-human-typing";
    let (backend, state) = pane(session_id, "$ ");
    reference_chat_runtime()
        .input
        .note_raw_input(session_id, reference_input::SystemReferenceClock.now_ms());

    let error = handle(
        &state,
        AgentControlOp::Send {
            expected_conversation_id: None,
            session_id: session_id.to_string(),
            text: "echo hi".into(),
            request_id: Some("human-1".into()),
            receipt: false,
        },
    )
    .await
    .expect_err("a recent keystroke is a conflict");

    assert_eq!(
        error.code,
        ScopeErrorCode::ControlConflict,
        "{}",
        error.message
    );
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(backend.writes.lock().expect("writes").is_empty());
}

#[tokio::test]
async fn typing_in_another_pane_does_not_allow_a_supervisor_send_after_500ms() {
    let session_id = "agent-control-human-cross-pane";
    let (backend, state) = pane(session_id, "$ ");
    let now = reference_input::SystemReferenceClock.now_ms();
    let input = &reference_chat_runtime().input;
    // Model A's key, then B's key 500ms later without sleeping. B's note used to prune
    // A's stamp, letting the real Send path write into a pane a person was still using.
    input.note_raw_input(session_id, now - 500);
    input.note_raw_input("agent-control-human-cross-pane-other", now);

    let error = handle(&state, send_op(session_id, "human-cross-pane-send"))
        .await
        .expect_err("another pane's input must not bypass the human-typing guard");

    assert_eq!(
        error.code,
        ScopeErrorCode::ControlConflict,
        "{}",
        error.message
    );
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the supervisor must never reach the backend writer"
    );
    assert!(backend.writes.lock().expect("writes").is_empty());
    assert!(backend.signals.lock().expect("signals").is_empty());
}

#[test]
fn the_cross_pane_human_typing_guard_expires_at_exactly_its_window() {
    let input = reference_input::ReferenceInputQueue::new();
    let typed_at = 1_000;
    input.note_raw_input("human-boundary-a", typed_at);
    input.note_raw_input("human-boundary-b", typed_at + 500);

    for elapsed in [500, policy::HUMAN_TYPING_WINDOW_MS - 1] {
        let error = refuse_if_human_typing_at(&input, "human-boundary-a", typed_at + elapsed)
            .expect_err("A remains protected even though B was typed into");
        assert_eq!(
            error.code,
            ScopeErrorCode::ControlConflict,
            "elapsed={elapsed}"
        );
    }
    // No new note prunes A here: the guard itself must stop refusing at the boundary.
    assert_eq!(input.last_raw_input_ms("human-boundary-a"), Some(typed_at));
    for elapsed in [
        policy::HUMAN_TYPING_WINDOW_MS,
        policy::HUMAN_TYPING_WINDOW_MS + 1,
    ] {
        assert!(
            refuse_if_human_typing_at(&input, "human-boundary-a", typed_at + elapsed).is_ok(),
            "elapsed={elapsed}"
        );
    }
    assert!(refuse_if_human_typing_at(&input, "never-typed", typed_at).is_ok());
}

#[tokio::test]
async fn an_outcome_unknown_send_is_not_retried() {
    let session_id = "agent-control-outcome-unknown";
    let (backend, state) = pane(session_id, "$ ");
    backend
        .fail_writes
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let op = AgentControlOp::Send {
        expected_conversation_id: None,
        session_id: session_id.to_string(),
        text: "echo hi".into(),
        request_id: Some("unknown-1".into()),
        receipt: false,
    };

    let first = handle(&state, op.clone())
        .await
        .expect_err("the write failed");
    assert_eq!(
        first.code,
        ScopeErrorCode::OperationOutcomeUnknown,
        "{}",
        first.message
    );
    let attempts = backend
        .write_attempts
        .load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(attempts, 1);

    let second = handle(&state, op)
        .await
        .expect_err("the same id is not typed again");
    assert_eq!(
        second.code,
        ScopeErrorCode::OperationOutcomeUnknown,
        "{}",
        second.message
    );
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        attempts,
        "outcome-unknown is held and never replayed"
    );
}

#[tokio::test]
async fn a_revoked_authorizer_types_nothing() {
    let session_id = "agent-control-revoked-midway";
    let (backend, state) = pane(session_id, "$ ");
    let authorize = Arc::new(|| {
        Err(reference_chat_scope(
            ScopeErrorCode::Unauthorized,
            "the caller's device is no longer authorized",
        ))
    });

    let error = handle_as(
        &state,
        AgentControlOp::Send {
            expected_conversation_id: None,
            session_id: session_id.to_string(),
            text: "echo hi".into(),
            request_id: Some("revoked-1".into()),
            receipt: false,
        },
        "dev-revoked",
        Some(authorize),
    )
    .await
    .expect_err("a revoke before the first byte types nothing");

    assert_eq!(
        error.code,
        ScopeErrorCode::Unauthorized,
        "{}",
        error.message
    );
    assert!(backend.writes.lock().expect("writes").is_empty());
    let audit = state.agent_control_audit.recent();
    let record = audit.last().expect("the refusal is audited");
    assert_eq!(record.device_id, "dev-revoked");
    assert_eq!(record.op, "send");
    assert_eq!(record.code, "UNAUTHORIZED");
}

/// A delivery with or without a conversation precondition asks its authorizer at the first byte.
#[tokio::test]
async fn a_revoked_authorizer_delivers_nothing() {
    for (session_id, expected_conversation_id) in [
        ("agent-control-deliver-revoked", None),
        (
            "agent-control-deliver-revoked-guarded",
            Some("conv-1".to_string()),
        ),
    ] {
        let (backend, state) = pane(session_id, "$ ");
        state
            .agent_events
            .set_provider_session_id(session_id, Some("conv-1"));
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Screen,
        ));
        let error = handle_as(
            &state,
            AgentControlOp::Deliver {
                session_id: session_id.to_string(),
                text: "echo hi".into(),
                request_id: format!("{session_id}-1"),
                observe_ms: 0,
                expected_conversation_id,
            },
            "dev-revoked",
            Some(Arc::new(|| {
                Err(reference_chat_scope(
                    ScopeErrorCode::Unauthorized,
                    "the caller's device is no longer authorized",
                ))
            })),
        )
        .await
        .expect_err("a revoke before the first byte delivers nothing");
        assert_eq!(
            error.code,
            ScopeErrorCode::Unauthorized,
            "{session_id}: {}",
            error.message
        );
        assert!(backend.writes.lock().expect("writes").is_empty());
    }
}

/// The device that asked is revoked while the ask is open: the answer is not typed for it.
#[tokio::test]
async fn an_ask_answered_after_its_device_is_revoked_types_nothing() {
    use crate::agent_control::{AskHold, InboxAnswerPayload};
    let session_id = "team-ask-revoked";
    let (backend, state, _dir) = team_pane(session_id);
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Screen,
    ));
    let team = team_machine(&state).await.expect("the team machine");
    let item_id = inbox_item_id("ask-revoked-1");
    let mut changes = team.inbox.subscribe(&item_id);
    let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut payload = ask_payload("ask-revoked-1", session_id, &["yes", "no"]);
    payload.deliver_to_session = true;
    payload.hold = AskHold {
        blocking: true,
        replace_key: None,
        secret_request: None,
    };
    let asked = {
        let state = Arc::clone(&state);
        let revoked = Arc::clone(&revoked);
        tokio::spawn(async move {
            handle_as(
                &state,
                AgentControlOp::Ask(payload),
                "dev-revoked",
                Some(Arc::new(move || {
                    if revoked.load(std::sync::atomic::Ordering::SeqCst) {
                        return Err(reference_chat_scope(
                            ScopeErrorCode::Unauthorized,
                            "the caller's device is no longer authorized",
                        ));
                    }
                    Ok(())
                })),
            )
            .await
        })
    };
    inbox_changed(&mut changes).await;
    revoked.store(true, std::sync::atomic::Ordering::SeqCst);
    handle(
        &state,
        AgentControlOp::InboxAnswer(InboxAnswerPayload {
            request_id: "answer-revoked".into(),
            ask_id: item_id,
            answer: String::new(),
            option_index: Some(0),
            sealed_payload: None,
        }),
    )
    .await
    .expect("the answer is recorded");

    let error = asked
        .await
        .expect("the ask task")
        .expect_err("a revoked asker's answer is not typed");
    assert_eq!(
        error.code,
        ScopeErrorCode::Unauthorized,
        "{}",
        error.message
    );
    assert!(backend.writes.lock().expect("writes").is_empty());
}

/// A device holding a machine Control grant is refused until the owner turns agent control on.
#[tokio::test]
async fn a_disabled_policy_refuses_injection() {
    let session_id = "agent-control-disabled-policy";
    let (backend, state) = pane(session_id, "$ ");
    let pin = state
        .auth_manager
        .issue_test_grant(
            crate::remote::auth::DevicePermission::Control,
            crate::remote::auth::DeviceAccessScope::Machine,
        )
        .expect("machine control pin");
    let (token, _device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "hub")
        .expect("exchange");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().expect("header"),
    );
    let send = |request_id: &str| {
        Ok(Json(SendBody {
            expected_conversation_id: None,
            text: "echo hi".into(),
            request_id: Some(request_id.into()),
            observe_ms: None,
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        }))
    };

    assert!(
        !state.agent_control_policy.enabled(),
        "agent control is off on a fresh state"
    );
    let refused = http_send(
        State(Arc::clone(&state)),
        headers.clone(),
        AxumPath(session_id.to_string()),
        send("disabled-1"),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(refused.into_body(), 64 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(body["error"]["code"], "FORBIDDEN", "{body}");
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(backend.writes.lock().expect("writes").is_empty());

    state
        .set_agent_control(true, Vec::new())
        .expect("enable in memory");
    let accepted = http_send(
        State(Arc::clone(&state)),
        headers,
        AxumPath(session_id.to_string()),
        send("enabled-1"),
    )
    .await;
    assert_eq!(accepted.status(), StatusCode::OK);
    assert!(
        !backend.writes.lock().expect("writes").is_empty(),
        "the enabled send typed its keys"
    );
}

fn supervisor(
    account: &str,
    fence: u64,
) -> Option<ferryx_agent_control_proto::fence::SupervisorFence> {
    Some(ferryx_agent_control_proto::fence::SupervisorFence::new(
        account, fence,
    ))
}

fn send_op(session_id: &str, request_id: &str) -> AgentControlOp {
    AgentControlOp::Send {
        expected_conversation_id: None,
        session_id: session_id.to_string(),
        text: "echo hi".into(),
        request_id: Some(request_id.into()),
        receipt: false,
    }
}

fn error_code(response: &crate::daemon::protocol::DaemonResponse) -> Option<&str> {
    match response {
        crate::daemon::protocol::DaemonResponse::Error { code, .. } => code.as_deref(),
        _ => None,
    }
}

#[tokio::test]
async fn a_stale_supervisor_fence_is_refused_and_leaves_the_pane_untouched() {
    let session_id = "agent-control-fence-stale";
    let (backend, state) = pane(session_id, "$ ");

    let newer = handle_fenced(
        &state,
        send_op(session_id, "fence-2"),
        supervisor("user-1", 2),
    )
    .await;
    assert!(
        matches!(
            newer,
            crate::daemon::protocol::DaemonResponse::AgentControlOk { .. }
        ),
        "{newer:?}"
    );
    let typed = backend
        .write_attempts
        .load(std::sync::atomic::Ordering::SeqCst);
    assert!(typed > 0, "the current holder's send typed");

    let stale = handle_fenced(
        &state,
        send_op(session_id, "fence-1"),
        supervisor("user-1", 1),
    )
    .await;
    assert_eq!(
        error_code(&stale),
        Some("STALE_SUPERVISOR_FENCE"),
        "{stale:?}"
    );
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        typed,
        "a stale supervisor typed nothing"
    );
    assert_eq!(state.supervisor_fence.max_for("user-1").await, 2);
    let audit = state.agent_control_audit.recent();
    assert_eq!(
        audit.last().expect("the refusal is audited").code,
        "STALE_SUPERVISOR_FENCE"
    );
}

#[tokio::test]
async fn an_equal_fence_passes_and_a_request_without_one_is_never_fenced() {
    let session_id = "agent-control-fence-manual";
    let (backend, state) = pane(session_id, "$ ");
    state
        .supervisor_fence
        .admit(&supervisor("user-1", 9).unwrap())
        .await
        .unwrap();

    let same = handle_fenced(
        &state,
        send_op(session_id, "fence-9"),
        supervisor("user-1", 9),
    )
    .await;
    assert!(
        matches!(
            same,
            crate::daemon::protocol::DaemonResponse::AgentControlOk { .. }
        ),
        "the holder's own fence is not stale: {same:?}"
    );
    let after_holder = backend
        .write_attempts
        .load(std::sync::atomic::Ordering::SeqCst);
    // A person's or an older hub's request carries no fence: accepted after the max rose.
    let manual = handle_fenced(&state, send_op(session_id, "manual-1"), None).await;
    assert!(
        matches!(
            manual,
            crate::daemon::protocol::DaemonResponse::AgentControlOk { .. }
        ),
        "{manual:?}"
    );
    assert!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst)
            > after_holder
    );
}

#[tokio::test]
async fn a_paired_send_with_a_stale_fence_is_refused_before_typing() {
    let session_id = "agent-control-fence-paired";
    let (backend, state) = pane(session_id, "$ ");
    state
        .set_agent_control(true, Vec::new())
        .expect("enable in memory");
    let pin = state
        .auth_manager
        .issue_test_grant(
            crate::remote::auth::DevicePermission::Control,
            crate::remote::auth::DeviceAccessScope::Machine,
        )
        .expect("machine control pin");
    let (token, _device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "hub")
        .expect("exchange");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().expect("header"),
    );
    let pushed = http_supervisor_fence(
        State(Arc::clone(&state)),
        headers.clone(),
        Ok(Json(FenceBody {
            account: "user-1".into(),
            fence: 5,
            supervisor_id: None,
        })),
    )
    .await;
    assert_eq!(pushed.status(), StatusCode::OK);

    let refused = http_send(
        State(Arc::clone(&state)),
        headers.clone(),
        AxumPath(session_id.to_string()),
        Ok(Json(SendBody {
            expected_conversation_id: None,
            text: "echo hi".into(),
            request_id: Some("paired-stale".into()),
            observe_ms: None,
            supervisor_fence: Some(4),
            supervisor_account: Some("user-1".into()),
            supervisor_id: None,
        })),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(refused.into_body(), 64 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(body["error"]["code"], "STALE_SUPERVISOR_FENCE", "{body}");
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    // A lower fence push is refused too: the old holder cannot lower the maximum.
    let lowered = http_supervisor_fence(
        State(Arc::clone(&state)),
        headers.clone(),
        Ok(Json(FenceBody {
            account: "user-1".into(),
            fence: 3,
            supervisor_id: None,
        })),
    )
    .await;
    assert_eq!(lowered.status(), StatusCode::CONFLICT);

    // Another bot's lease has its own fence sequence: its first fence is not stale
    // against the default bot's maximum, and the answer names the bot.
    let work = http_supervisor_fence(
        State(Arc::clone(&state)),
        headers.clone(),
        Ok(Json(FenceBody {
            account: "user-1".into(),
            fence: 1,
            supervisor_id: Some("work".into()),
        })),
    )
    .await;
    assert_eq!(work.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(work.into_body(), 64 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(
        body,
        serde_json::json!({ "account": "user-1", "fence": 1, "supervisorId": "work" })
    );
    assert_eq!(state.supervisor_fence.max_for("user-1").await, 5);
    // A malformed bot id is refused before anything is typed.
    let malformed = http_send(
        State(Arc::clone(&state)),
        headers.clone(),
        AxumPath(session_id.to_string()),
        Ok(Json(SendBody {
            expected_conversation_id: None,
            text: "echo hi".into(),
            request_id: Some("paired-malformed".into()),
            observe_ms: None,
            supervisor_fence: Some(9),
            supervisor_account: Some("user-1".into()),
            supervisor_id: Some("../work".into()),
        })),
    )
    .await;
    assert_ne!(malformed.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(malformed.into_body(), 64 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(body["error"]["code"], "INVALID_REQUEST", "{body}");
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    let manual = http_send(
        State(Arc::clone(&state)),
        headers,
        AxumPath(session_id.to_string()),
        Ok(Json(SendBody {
            expected_conversation_id: None,
            text: "echo hi".into(),
            request_id: Some("paired-manual".into()),
            observe_ms: None,
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        })),
    )
    .await;
    assert_eq!(
        manual.status(),
        StatusCode::OK,
        "a send without a fence is never fenced"
    );
}

#[tokio::test]
async fn http_team_refuses_non_string_supervisor_id() {
    let session_id = "agent-control-team-bad-bot";
    let (_backend, state) = pane(session_id, "$ ");
    state
        .set_agent_control(true, Vec::new())
        .expect("enable in memory");
    let pin = state
        .auth_manager
        .issue_test_grant(
            crate::remote::auth::DevicePermission::Control,
            crate::remote::auth::DeviceAccessScope::Machine,
        )
        .expect("machine control pin");
    let (token, _device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "hub")
        .expect("exchange");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().expect("header"),
    );
    let overlong = "a".repeat(33);
    for bad in [
        serde_json::json!(null),
        serde_json::json!(123),
        serde_json::json!(true),
        serde_json::json!([]),
        serde_json::json!({}),
        serde_json::json!(""),
        serde_json::json!("Work"),
        serde_json::json!("../x"),
        serde_json::json!("1abc"),
        serde_json::json!(overlong),
    ] {
        let response = http_team(
            State(Arc::clone(&state)),
            headers.clone(),
            AxumPath("triage".to_string()),
            Ok(Json(serde_json::json!({
                "requestId": "r-bad-bot",
                "sessionId": session_id,
                "state": "done",
                "supervisorId": bad,
            }))),
        )
        .await;
        assert_ne!(response.status(), StatusCode::OK, "accepted {bad}");
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body"),
        )
        .expect("json");
        assert_eq!(body["error"]["code"], "INVALID_REQUEST", "{bad}: {body}");
    }
}

#[tokio::test]
async fn events_and_wait_replay_a_gap_and_a_matching_reading() {
    let session_id = "agent-control-gap";
    let (_backend, state) = pane(session_id, "$ ");
    for index in 0..=events::AGENT_EVENT_RETAIN {
        state.agent_events.publish(events::ObservationDraft {
            session_id: session_id.to_string(),
            state: if index % 2 == 0 {
                AgentControlState::Working
            } else {
                AgentControlState::Idle
            },
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some(format!("rev-{index}")),
            workspace_id: None,
            outcome: None,
            lease_expires_at_ms: None,
            interrupted: false,
        });
    }

    let gapped = handle(
        &state,
        AgentControlOp::Events {
            instance: None,
            after: 0,
        },
    )
    .await
    .expect("a fallen cursor is still a successful replay");
    assert_eq!(gapped["gap"], true, "{gapped}");
    assert!(!gapped["snapshot"].as_array().unwrap().is_empty());

    let waited = handle(
        &state,
        AgentControlOp::Wait {
            session_id: session_id.to_string(),
            until: "any".into(),
            instance: None,
            after_revision: None,
            after: 0,
            timeout_ms: 1_000,
        },
    )
    .await
    .expect("wait reports the gap instead of blocking");
    assert_eq!(waited["gap"], true, "{waited}");

    let latest = state.agent_events.latest(session_id).unwrap();
    let tail = handle(
        &state,
        AgentControlOp::Events {
            instance: Some(state.agent_events.instance().to_owned()),
            after: latest.sequence.saturating_sub(1),
        },
    )
    .await
    .expect("a cursor inside the tail replays");
    assert_eq!(tail["gap"], false, "{tail}");
    assert!(!tail["events"].as_array().unwrap().is_empty());
}

const CODEX_APPROVAL: &str =
    include_str!("../../../ferryx-remote-chat/src/fixtures/codex/approval-command.txt");

/// A Slack approval click answers the card that is on the pane. The click carries the
/// prompt id and the screen revision the owner saw, and the answer goes through the
/// same handler as every other agent-control answer.
#[cfg(feature = "hub")]
#[tokio::test]
async fn a_slack_approval_answers_a_claude_card_and_a_codex_card() {
    for (session_id, screen) in [
        ("slack-approval-claude", CLAUDE_APPROVAL),
        ("slack-approval-codex", CODEX_APPROVAL),
    ] {
        let (backend, state) = pane(session_id, screen);
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        let prompt_id = read["session"]["pending"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("pending prompt: {read}"))
            .to_string();
        let revision = read["session"]["screenRevision"]
            .as_str()
            .unwrap_or_else(|| panic!("revision: {read}"))
            .to_string();
        let payload = serde_json::json!({
            "type": "block_actions",
            "user": {"id": "UOWNER"},
            "actions": [{
                "value": format!("ferryx:approval:{session_id}:{prompt_id}:{revision}:0:once")
            }]
        });
        let op = ferryx_hub::chat::approval::slack_approval_op(&payload, "UOWNER", "local")
            .expect("owner click")
            .expect("an approval op");
        let mapped = crate::hub_runtime::to_agent_control_op(&op).expect("daemon op");
        let result = handle(&state, mapped)
            .await
            .expect("the slack approval is typed");
        assert_eq!(result["receipt"]["stage"], "accepted", "{result}");
        assert!(
            !backend.writes.lock().expect("writes").is_empty(),
            "{session_id} typed the approval"
        );
    }
}

const CODEX_MENU: &str = include_str!("../../../ferryx-remote-chat/src/fixtures/codex/menu.txt");

async fn desktop_prompt(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> crate::daemon::protocol::AgentPromptView {
    prompt_get(state, session_id, Some("codex".into()))
        .await
        .expect("the screen is readable")
        .expect("the menu is a prompt")
}

/// Keep the real daemon journal, but use the deterministic screen backend for prompt reads.
async fn durable_prompt_pane(
    session_id: &str,
    screen: &str,
) -> (tempfile::TempDir, Arc<FixedPane>, Arc<RemoteGatewayState>) {
    let (root, services) = ferryx_foundation::blocking::run_blocking(|| {
        let root = tempfile::tempdir().expect("temporary daemon root");
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        let services = server
            .remote_state()
            .machine_services
            .clone()
            .expect("daemon services");
        Ok((root, services))
    })
    .await
    .expect("daemon journal");
    let (backend, mut state) = pane(session_id, screen);
    Arc::get_mut(&mut state)
        .expect("unpublished gateway")
        .machine_services = Some(services);
    (root, backend, state)
}

fn stored_prompt(revision: String) -> crate::daemon::protocol::AgentPromptView {
    crate::daemon::protocol::AgentPromptView {
        prompt_id: "durable-card".into(),
        screen_revision: revision,
        question: "Resume the pending operation?".into(),
        options: vec![crate::daemon::protocol::AgentPromptViewOption {
            key: "0".into(),
            label: "Resume".into(),
        }],
        kind: crate::daemon::protocol::AgentPromptViewKind::Approval,
        needs_confirmation: true,
        answer_status: None,
    }
}

async fn store_prompt(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    view: &crate::daemon::protocol::AgentPromptView,
) {
    let input = pending_input_of(session_id, view);
    on_pending_journal(state, move |journal| {
        crate::agent_control::pending_input::open(journal, input, pending_now_secs())
    })
    .await
    .expect("journal installed")
    .expect("card persisted");
}

/// A gateway over `screen` whose journal lives in `root`, as a daemon (re)started on that root
/// would open it. Two calls with one root are two incarnations of one journal.
async fn durable_pane_at(
    root: &std::path::Path,
    session_id: &str,
    screen: &str,
) -> (Arc<FixedPane>, Arc<RemoteGatewayState>) {
    let root = root.to_path_buf();
    let services = ferryx_foundation::blocking::run_blocking(move || {
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.join("config")),
            Some(root.join("auth")),
        );
        Ok(server
            .remote_state()
            .machine_services
            .clone()
            .expect("daemon services"))
    })
    .await
    .expect("daemon journal");
    let (backend, mut state) = pane(session_id, screen);
    Arc::get_mut(&mut state)
        .expect("unpublished gateway")
        .machine_services = Some(services);
    (backend, state)
}

fn recorded_card(
    state: &Arc<RemoteGatewayState>,
    prompt_id: &str,
) -> crate::agent_control::pending_input::PendingInput {
    crate::agent_control::pending_input::get(
        &state
            .machine_services
            .as_ref()
            .expect("daemon journal")
            .workspaces
            .journal,
        prompt_id,
    )
    .expect("journal readable")
    .expect("the read recorded the card")
}

#[tokio::test]
async fn a_generic_read_records_the_card_and_types_nothing() {
    let root = tempfile::tempdir().expect("root");
    let session_id = "agent-control-durable-read";
    let (backend, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;

    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.into(),
        },
    )
    .await
    .expect("read");
    let prompt_id = read["session"]["pending"]["id"]
        .as_str()
        .expect("a card")
        .to_string();
    let revision = read["session"]["screenRevision"]
        .as_str()
        .expect("a revision")
        .to_string();

    let stored = recorded_card(&state, &prompt_id);
    assert!(stored.is_open(), "the read leaves the card answerable");
    assert_eq!(stored.session_id, session_id);
    assert_eq!(
        stored.screen_revision, revision,
        "bound to the screen the read reported"
    );
    assert!(stored.attempt.is_none(), "a read only records the card");
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn an_identical_retry_after_a_restart_returns_the_first_receipt_and_types_nothing() {
    let root = tempfile::tempdir().expect("root");
    let session_id = "agent-control-durable-restart";

    let (typed, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.into(),
        },
    )
    .await
    .expect("read");
    let prompt_id = read["session"]["pending"]["id"]
        .as_str()
        .expect("a card")
        .to_string();
    let revision = read["session"]["screenRevision"]
        .as_str()
        .expect("a revision")
        .to_string();

    let accepted = handle(
        &state,
        answer(session_id, &prompt_id, &revision, Some("r1")),
    )
    .await
    .expect("the answered card is typed");
    assert_eq!(accepted["receipt"]["stage"], "accepted", "{accepted}");
    assert_eq!(accepted["receipt"]["requestId"], "r1", "{accepted}");
    assert!(
        !typed.writes.lock().expect("writes").is_empty(),
        "the first answer typed"
    );
    assert!(
        recorded_card(&state, &prompt_id).resolution.is_some(),
        "the delivery is resolved"
    );
    drop(state);

    let (restarted, next) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
    let retried = handle(&next, answer(session_id, &prompt_id, &revision, Some("r2")))
        .await
        .expect("an identical retry is answered from the journal");

    assert_eq!(
        retried["receipt"]["requestId"], "r1",
        "the first attempt's id, not the retry's: {retried}"
    );
    assert_eq!(
        retried, accepted,
        "a retry replays the receipt the delivery produced"
    );
    assert_eq!(
        restarted
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(
        restarted.writes.lock().expect("writes").is_empty(),
        "a replayed answer types nothing"
    );
}

#[tokio::test]
async fn a_conflicting_answer_after_a_restart_is_refused_and_types_nothing() {
    let root = tempfile::tempdir().expect("root");
    let session_id = "agent-control-durable-conflict";

    let (typed, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.into(),
        },
    )
    .await
    .expect("read");
    let prompt_id = read["session"]["pending"]["id"]
        .as_str()
        .expect("a card")
        .to_string();
    let revision = read["session"]["screenRevision"]
        .as_str()
        .expect("a revision")
        .to_string();
    handle(
        &state,
        answer(session_id, &prompt_id, &revision, Some("r1")),
    )
    .await
    .expect("the answered card is typed");
    assert!(
        !typed.writes.lock().expect("writes").is_empty(),
        "the first answer typed"
    );
    drop(state);

    let (restarted, next) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
    let other = AgentControlOp::Answer {
        session_id: session_id.into(),
        prompt_id: prompt_id.clone(),
        screen_revision: revision,
        answer: ReferencePromptAnswer {
            option_index: Some(1),
            ..Default::default()
        },
        request_id: Some("r2".into()),
    };
    let error = handle(&next, other)
        .await
        .expect_err("a second, different answer is refused");

    assert_eq!(
        error.code,
        ScopeErrorCode::RequestConflict,
        "{}",
        error.message
    );
    assert_eq!(
        restarted
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(
        restarted.writes.lock().expect("writes").is_empty(),
        "the refused answer typed nothing"
    );
    let settled = recorded_card(&next, &prompt_id);
    assert_eq!(
        settled.attempt.and_then(|attempt| attempt.outcome),
        Some("accepted".to_string())
    );
}

#[tokio::test]
async fn a_definitely_untyped_answer_leaves_the_card_answerable() {
    let root = tempfile::tempdir().expect("root");
    let session_id = "agent-control-durable-not-typed";
    let (backend, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.into(),
        },
    )
    .await
    .expect("read");
    let prompt_id = read["session"]["pending"]["id"]
        .as_str()
        .expect("a card")
        .to_string();
    let revision = read["session"]["screenRevision"]
        .as_str()
        .expect("a revision")
        .to_string();

    let mut no_such_option = answer(session_id, &prompt_id, &revision, Some("r1"));
    if let AgentControlOp::Answer { answer, .. } = &mut no_such_option {
        answer.option_index = Some(99);
    }
    let refused = handle(&state, no_such_option)
        .await
        .expect_err("an option the card does not have is refused before a key");
    assert_eq!(
        refused.code,
        ScopeErrorCode::InvalidRequest,
        "{}",
        refused.message
    );
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let stored = recorded_card(&state, &prompt_id);
    assert!(
        stored.is_open(),
        "a refusal before the write leaves the question open"
    );
    assert!(
        stored.attempt.is_none(),
        "an untyped attempt is cleared, so anyone may claim again"
    );

    let accepted = handle(
        &state,
        answer(session_id, &prompt_id, &revision, Some("r2")),
    )
    .await
    .expect("the corrected retry is typed");
    assert_eq!(accepted["receipt"]["stage"], "accepted", "{accepted}");
    assert_eq!(accepted["receipt"]["requestId"], "r2", "{accepted}");
    assert!(!backend.writes.lock().expect("writes").is_empty());
}

#[tokio::test]
async fn an_unresolved_attempt_is_never_typed_again_under_another_request_id() {
    let root = tempfile::tempdir().expect("root");
    let session_id = "agent-control-durable-ambiguous";
    let (backend, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.into(),
        },
    )
    .await
    .expect("read");
    let prompt_id = read["session"]["pending"]["id"]
        .as_str()
        .expect("a card")
        .to_string();
    let revision = read["session"]["screenRevision"]
        .as_str()
        .expect("a revision")
        .to_string();
    let claimed = crate::agent_control::pending_input::claim_for_delivery(
        &state
            .machine_services
            .as_ref()
            .expect("journal")
            .workspaces
            .journal,
        &prompt_id,
        session_id,
        "the-attempt-that-died",
        &serde_json::json!({ "optionIndex": 0 }),
        pending_now_secs(),
    )
    .expect("claim");
    assert_eq!(claimed, crate::agent_control::pending_input::Claim::Claimed);

    let error = handle(
        &state,
        answer(session_id, &prompt_id, &revision, Some("r2")),
    )
    .await
    .expect_err("an unresolved attempt is not permission to type again");

    assert_eq!(
        error.code,
        ScopeErrorCode::ControlConflict,
        "{}",
        error.message
    );
    let same_id = handle(
        &state,
        answer(
            session_id,
            &prompt_id,
            &revision,
            Some("the-attempt-that-died"),
        ),
    )
    .await
    .expect_err("reusing the unresolved attempt's own id is not a second write either");
    assert_eq!(
        same_id.code,
        ScopeErrorCode::ControlConflict,
        "{}",
        same_id.message
    );
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "nothing was typed"
    );
}

#[tokio::test]
async fn agent_prompt_get_returns_the_stored_card_when_live_detection_finds_nothing() {
    let session_id = "agent-prompt-durable-fallback";
    let (_root, backend, state) = durable_prompt_pane(session_id, "$ ").await;
    let snapshot = reference_chat_snapshot_screen(&state, &control_target(&state, session_id))
        .await
        .expect("screen snapshot");
    let stored = stored_prompt(snapshot.revision);
    store_prompt(&state, session_id, &stored).await;

    let actual = prompt_get(&state, session_id, Some("codex".into()))
        .await
        .expect("readable journal")
        .expect("stored card");

    assert_eq!(
        actual, stored,
        "every existing wire field survives the fallback"
    );
    // A second read must not lose the row to the no-live-card reconciliation.
    assert_eq!(
        prompt_get(&state, session_id, None)
            .await
            .expect("readable"),
        Some(stored)
    );
    assert!(backend.writes.lock().expect("writes").is_empty());
}

#[tokio::test]
async fn agent_prompt_get_prioritizes_ambiguous_card_then_reveals_live_card_after_dismissal() {
    let session_id = "agent-prompt-live-wins";
    let (_root, backend, state) = durable_prompt_pane(session_id, CODEX_MENU).await;
    let live = desktop_prompt(&state, session_id).await;
    let stored = stored_prompt(live.screen_revision.clone());
    assert_ne!(stored.prompt_id, live.prompt_id);
    store_prompt(&state, session_id, &stored).await;
    let journal = &state.machine_services.as_ref().unwrap().workspaces.journal;
    crate::agent_control::pending_input::claim(
        journal,
        &stored.prompt_id,
        session_id,
        "request-ambiguous-live",
        &serde_json::json!({"optionIndex": 0}),
        pending_now_secs(),
    )
    .unwrap();

    let first = desktop_prompt(&state, session_id).await;
    assert_eq!(first.prompt_id, stored.prompt_id);
    assert_eq!(first.screen_revision, stored.screen_revision);
    assert_eq!(first.answer_status.as_deref(), Some("outcomeUnknown"));
    crate::agent_control::pending_input::dismiss_ambiguous_for_screen(
        journal,
        &stored.prompt_id,
        session_id,
        &stored.screen_revision,
        pending_now_secs(),
    )
    .unwrap();
    let next = desktop_prompt(&state, session_id).await;
    assert_eq!(next.prompt_id, live.prompt_id);
    assert_eq!(next.screen_revision, live.screen_revision);
    assert_eq!(next.answer_status, None);
    assert!(backend.writes.lock().expect("writes").is_empty());
}

#[tokio::test]
async fn agent_prompt_get_returns_an_ambiguous_card_when_the_screen_revision_changes() {
    let session_id = "agent-prompt-other-screen";
    let (_root, _backend, state) = durable_prompt_pane(session_id, "$ ").await;
    let snapshot = reference_chat_snapshot_screen(&state, &control_target(&state, session_id))
        .await
        .expect("screen snapshot");
    let stored = stored_prompt(format!("{}-different", snapshot.revision));
    store_prompt(&state, session_id, &stored).await;
    let input = crate::agent_control::pending_input::get(
        &state.machine_services.as_ref().unwrap().workspaces.journal,
        &stored.prompt_id,
    )
    .unwrap()
    .unwrap();
    crate::agent_control::pending_input::claim(
        &state.machine_services.as_ref().unwrap().workspaces.journal,
        &stored.prompt_id,
        session_id,
        "request-ambiguous",
        &serde_json::json!({"optionIndex": 0}),
        input.opened_at + 1,
    )
    .unwrap();

    let visible = prompt_get(&state, session_id, Some("codex".into()))
        .await
        .expect("readable")
        .expect("ambiguous card remains visible");
    assert_eq!(visible.prompt_id, stored.prompt_id);
    assert_eq!(
        visible.screen_revision, stored.screen_revision,
        "never authorize against the changed screen"
    );
    assert_eq!(visible.answer_status.as_deref(), Some("outcomeUnknown"));
}

fn pick(key: &str) -> crate::daemon::protocol::AgentPromptAnswerInput {
    crate::daemon::protocol::AgentPromptAnswerInput {
        key: Some(key.into()),
        text: None,
    }
}

#[tokio::test]
async fn agent_prompt_get_reads_a_three_option_menu_as_a_choice() {
    let session_id = "agent-prompt-get-menu";
    let (backend, state) = pane(session_id, CODEX_MENU);

    let prompt = desktop_prompt(&state, session_id).await;

    assert_eq!(
        prompt.kind,
        crate::daemon::protocol::AgentPromptViewKind::Choice
    );
    let keys: Vec<&str> = prompt
        .options
        .iter()
        .map(|option| option.key.as_str())
        .collect();
    assert_eq!(keys, vec!["0", "1", "2"]);
    assert!(!prompt.prompt_id.is_empty() && !prompt.screen_revision.is_empty());
    let wire = serde_json::to_value(&prompt).expect("wire");
    assert_eq!(wire["kind"], "choice", "{wire}");
    // The update menu is a Menu card: picking an option is confirmed first, as on the phone.
    assert!(prompt.needs_confirmation);
    assert_eq!(wire["needsConfirmation"], true, "{wire}");
    assert_eq!(wire["options"].as_array().map(Vec::len), Some(3), "{wire}");
    assert!(
        wire["promptId"].is_string() && wire["screenRevision"].is_string(),
        "{wire}"
    );
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "a read types nothing"
    );

    let (_shell, idle) = pane("agent-prompt-get-shell", "$ ");
    assert_eq!(
        prompt_get(&idle, "agent-prompt-get-shell", None)
            .await
            .expect("readable"),
        None
    );
}

#[tokio::test]
async fn agent_prompt_answer_for_another_card_is_refused_and_types_nothing() {
    let session_id = "agent-prompt-answer-stale";
    let (backend, state) = pane(session_id, CODEX_MENU);
    let prompt = desktop_prompt(&state, session_id).await;

    let error = prompt_answer(
        &state,
        session_id.into(),
        another_occurrence(&prompt.prompt_id),
        prompt.screen_revision,
        pick("2"),
        Some("codex".into()),
    )
    .await
    .expect_err("a card the pane no longer shows is refused");

    assert_eq!(
        error.code,
        ScopeErrorCode::RequestConflict,
        "{}",
        error.message
    );
    match error_response(error) {
        crate::daemon::protocol::DaemonResponse::Error { code, .. } => {
            assert_eq!(code.as_deref(), Some("REQUEST_CONFLICT"));
        }
        other => panic!("a refusal is an error response: {other:?}"),
    }
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "a refused answer typed nothing"
    );
}

#[tokio::test]
async fn agent_prompt_answer_with_the_current_revision_writes_the_option_key() {
    let session_id = "agent-prompt-answer-current";
    // The menu redraws its highlight as each Down lands, as Codex does.
    let moved = crate::test_support::highlight_moved_down(
        CODEX_MENU,
        '\u{203a}',
        &["1. Update now", "2. Skip", "3. Skip until next version"],
    );
    let (backend, state) = moving_pane(session_id, CODEX_MENU, moved);
    let prompt = desktop_prompt(&state, session_id).await;

    let receipt = prompt_answer(
        &state,
        session_id.into(),
        prompt.prompt_id,
        prompt.screen_revision,
        pick("2"),
        Some("codex".into()),
    )
    .await
    .expect("the answer is typed");

    assert_eq!(receipt.target.backend_session_id, session_id);
    // The cursor starts on row 1, so the third option is two rows down, then Enter.
    assert_eq!(
        backend.writes.lock().expect("writes").clone(),
        vec![b"\x1b[B".to_vec(), b"\x1b[B".to_vec(), b"\r".to_vec()]
    );
}

const CLAUDE_QUESTION: &str =
    include_str!("../../../ferryx-remote-chat/src/fixtures/claude/prompt/question.screen");

/// Answer the claude question card, which takes typed text on its "Type something." row,
/// with `text`. Each call is its own pane, so the single-use ledger never decides it.
async fn answer_claude_question_with(
    session_id: &str,
    text: String,
) -> (
    Arc<FixedPane>,
    Result<crate::scoped_contracts::DeliveryReceipt, ScopeError>,
) {
    // The question redraws its highlight as each Down lands, as Claude does.
    let moved = crate::test_support::highlight_moved_down(
        CLAUDE_QUESTION,
        '\u{276f}',
        &["1. LM-O", "2. YCB-V", "3. T-LESS", "4. Type something."],
    );
    let (backend, state) = moving_pane(session_id, CLAUDE_QUESTION, moved);
    let prompt = prompt_get(&state, session_id, Some("claude".into()))
        .await
        .expect("the screen is readable")
        .expect("the question is a prompt");
    let result = prompt_answer(
        &state,
        session_id.into(),
        prompt.prompt_id,
        prompt.screen_revision,
        crate::daemon::protocol::AgentPromptAnswerInput {
            key: None,
            text: Some(text),
        },
        Some("claude".into()),
    )
    .await;
    (backend, result)
}

fn assert_refused_untyped(
    backend: &FixedPane,
    result: Result<crate::scoped_contracts::DeliveryReceipt, ScopeError>,
) {
    let error = result.expect_err("text over the cap is refused");
    assert_eq!(
        error.code,
        ScopeErrorCode::InvalidRequest,
        "{}",
        error.message
    );
    assert_eq!(
        backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "a refused answer typed nothing"
    );
}

#[tokio::test]
async fn agent_prompt_answer_text_at_the_cap_is_typed() {
    let text = "a".repeat(policy::AGENT_CONTROL_HTTP_BODY_MAX);
    let (backend, result) =
        answer_claude_question_with("agent-prompt-answer-at-cap", text.clone()).await;

    result.expect("text of exactly the cap is accepted");
    let writes = backend.writes.lock().expect("writes").clone();
    assert!(
        writes.iter().any(|write| write == text.as_bytes()),
        "the whole text was typed"
    );
}

#[tokio::test]
async fn agent_prompt_answer_text_over_the_cap_is_refused_and_types_nothing() {
    let text = "a".repeat(policy::AGENT_CONTROL_HTTP_BODY_MAX + 1);
    let (backend, result) = answer_claude_question_with("agent-prompt-answer-over-cap", text).await;

    assert_refused_untyped(&backend, result);
}

#[tokio::test]
async fn agent_prompt_answer_multibyte_text_over_the_byte_cap_is_refused() {
    // Three bytes a character: over the cap in bytes, well under it in characters.
    let text = "\u{AC00}".repeat(policy::AGENT_CONTROL_HTTP_BODY_MAX / 3 + 1);
    assert!(text.len() > policy::AGENT_CONTROL_HTTP_BODY_MAX);
    assert!(text.chars().count() < policy::AGENT_CONTROL_HTTP_BODY_MAX);
    let (backend, result) =
        answer_claude_question_with("agent-prompt-answer-multibyte", text).await;

    assert_refused_untyped(&backend, result);
}

#[test]
fn agent_prompt_requests_travel_in_camel_case() {
    let request = crate::daemon::protocol::DaemonRequest::AgentPromptAnswer {
        session_id: "s".into(),
        prompt_id: "p".into(),
        screen_revision: "r".into(),
        answer: pick("1"),
        registry_id: None,
    };
    let wire = serde_json::to_value(&request).expect("wire");
    assert_eq!(wire["type"], "agentPromptAnswer", "{wire}");
    assert_eq!(wire["screenRevision"], "r", "{wire}");
    assert_eq!(wire["answer"]["key"], "1", "{wire}");
    let get: crate::daemon::protocol::DaemonRequest =
        serde_json::from_value(serde_json::json!({"type": "agentPromptGet", "sessionId": "s"}))
            .expect("a get without a registry id parses");
    assert!(matches!(
        get,
        crate::daemon::protocol::DaemonRequest::AgentPromptGet {
            registry_id: None,
            ..
        }
    ));
    let view = crate::daemon::protocol::AgentPromptView {
        prompt_id: "p".into(),
        screen_revision: "r".into(),
        question: "q".into(),
        options: Vec::new(),
        kind: crate::daemon::protocol::AgentPromptViewKind::FreeText,
        needs_confirmation: false,
        answer_status: None,
    };
    let wire = serde_json::to_value(&view).expect("wire");
    assert_eq!(wire["needsConfirmation"], false, "{wire}");
    assert_eq!(wire["kind"], "freeText", "{wire}");
}

#[test]
fn agent_control_service_worktree_branch_reads_the_checked_out_branch() {
    let root = tempfile::tempdir().unwrap();
    crate::worktree::git::run_git(root.path(), &["init", "--quiet", "-b", "feat/pr-lane"]).unwrap();
    assert_eq!(
        worktree_branch(root.path()).as_deref(),
        Some("feat/pr-lane")
    );
    let plain = tempfile::tempdir().unwrap();
    assert_eq!(
        worktree_branch(&plain.path().join("missing")),
        None,
        "not a worktree"
    );
}

/// The branch comes from HEAD files, never from a git subprocess: a linked worktree's `.git`
/// file is followed to its admin directory, a subdirectory finds its worktree, and a detached
/// HEAD has no branch.
#[test]
fn agent_control_service_worktree_branch_follows_linked_worktrees_and_detached_heads() {
    let root = tempfile::tempdir().unwrap();
    let main = root.path().join("main");
    std::fs::create_dir_all(main.join("src")).unwrap();
    let git =
        |dir: &std::path::Path, args: &[&str]| crate::worktree::git::run_git(dir, args).unwrap();
    git(&main, &["init", "--quiet", "-b", "main"]);
    git(
        &main,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@e",
            "commit",
            "--quiet",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "init",
        ],
    );
    assert_eq!(
        worktree_branch(&main.join("src")).as_deref(),
        Some("main"),
        "a subdirectory"
    );
    let linked = root.path().join("linked");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "ferryx/ws/lane",
            linked.to_str().unwrap(),
        ],
    );
    assert!(
        linked.join(".git").is_file(),
        "a linked worktree has a .git file"
    );
    assert_eq!(worktree_branch(&linked).as_deref(), Some("ferryx/ws/lane"));
    assert_eq!(
        worktree_branch(&main).as_deref(),
        Some("main"),
        "each worktree has its own HEAD"
    );
    git(&linked, &["checkout", "--quiet", "--detach"]);
    assert_eq!(worktree_branch(&linked), None, "detached");
    std::fs::write(linked.join(".git"), "gitdir: missing-admin\n").unwrap();
    assert_eq!(worktree_branch(&linked), None, "a dangling gitdir");
}

/// A reftable repository's HEAD file is the stub `ref: refs/heads/.invalid`; its real branch
/// comes from git. Needs a git that can create reftable repositories (2.45+).
#[test]
fn agent_control_service_worktree_branch_asks_git_in_a_reftable_repository() {
    let root = tempfile::tempdir().unwrap();
    let init = [
        "init",
        "--quiet",
        "--ref-format=reftable",
        "-b",
        "feat/reftable",
    ];
    if let Err(error) = crate::worktree::git::run_git(root.path(), &init) {
        println!("skipped: this git cannot create a reftable repository: {error:?}");
        return;
    }
    let head = std::fs::read_to_string(root.path().join(".git").join("HEAD")).unwrap();
    assert_eq!(
        crate::remote::repo_discovery::parse_branch(&head).as_deref(),
        Some(".invalid"),
        "the HEAD file is the reftable stub"
    );
    assert_eq!(
        worktree_branch(root.path()).as_deref(),
        Some("feat/reftable")
    );
}

static RESOLVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn counting_resolve(_: &std::path::Path) -> Option<String> {
    RESOLVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Some("feat/cached".to_string())
}

#[tokio::test]
async fn agent_control_service_worktree_branch_is_cached_per_path() {
    let cache = WorktreeBranchCache::new();
    let path = std::path::Path::new("/repo/one");
    for _ in 0..5 {
        assert_eq!(
            cache.branch(path, counting_resolve).await.as_deref(),
            Some("feat/cached")
        );
    }
    assert_eq!(
        RESOLVES.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "one HEAD read per path within the TTL"
    );
    cache
        .branch(std::path::Path::new("/repo/two"), counting_resolve)
        .await;
    assert_eq!(
        RESOLVES.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "another path resolves on its own"
    );
}

/// A real daemon with one registered git workspace, for the spawn op.
async fn spawn_fixture() -> (
    tempfile::TempDir,
    crate::daemon::server::DaemonServer,
    String,
) {
    ferryx_foundation::blocking::run_blocking(|| {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.com"],
        ] {
            crate::worktree::git::run_git(&project, &args).unwrap();
        }
        std::fs::write(project.join("init.txt"), b"init").unwrap();
        crate::worktree::git::run_git(&project, &["add", "init.txt"]).unwrap();
        crate::worktree::git::run_git(&project, &["commit", "--no-gpg-sign", "-m", "init"])
            .unwrap();
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        server
            .handle_register_workspace("spawn-ws", project.to_str().unwrap())
            .unwrap();
        let cwd = std::fs::canonicalize(&project)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        Ok((root, server, cwd))
    })
    .await
    .unwrap()
}

/// A long-lived stand-in agent process, so a spawned pane stays live for the test.
fn sleeper() -> (String, Vec<String>) {
    if cfg!(windows) {
        (
            "cmd.exe".into(),
            vec!["/c".into(), "ping -n 120 127.0.0.1 >NUL".into()],
        )
    } else {
        ("/bin/sh".into(), vec!["-c".into(), "sleep 120".into()])
    }
}

fn spawn_op(
    cwd: &str,
    parent: Option<&str>,
    workspace: Option<&str>,
    request_id: &str,
) -> AgentControlOp {
    let (command, args) = sleeper();
    AgentControlOp::Spawn {
        agent: "claude".into(),
        cwd: cwd.to_string(),
        workspace_id: workspace.map(str::to_string),
        parent_session_id: parent.map(str::to_string),
        name: Some(format!("worker-{request_id}")),
        prompt: None,
        command: Some(command),
        args,
        request_id: request_id.to_string(),
        profile: None,
    }
}

fn spawned_id(value: &serde_json::Value) -> String {
    value["session"]["sessionId"]
        .as_str()
        .expect("a spawned session id")
        .to_string()
}

/// Closes every pane the test spawned, then re-raises the body's panic. A failing test must
/// fail, not wait out its live stand-in agents.
async fn finish(server: &crate::daemon::server::DaemonServer, outcome: std::thread::Result<()>) {
    for id in server.remote_state().session_backend.list_sessions().await {
        let _ = server.terminal_service().close_session(&id).await;
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

fn with_worker_profile(mut op: AgentControlOp) -> AgentControlOp {
    if let AgentControlOp::Spawn { profile, .. } = &mut op {
        *profile = Some(ferryx_agent_control_proto::LaunchProfile {
            role: ferryx_agent_control_proto::LaunchRole::Worker,
            instructions_file: None,
            mcp_servers: Vec::new(),
            permission: None,
            env: Default::default(),
            hub_env: Default::default(),
            vault: false,
        });
    }
    op
}

#[tokio::test]
async fn a_profile_for_an_agent_without_a_record_is_refused_before_a_pane_exists() {
    let (_root, server, cwd) = spawn_fixture().await;
    // aider has no capability record. The profile asks for a permission, which only a record can
    // translate; a profile that only turns the vault off needs none and would start anywhere.
    let binary = std::path::Path::new(&cwd).join(if cfg!(windows) { "aider.exe" } else { "aider" });
    std::fs::write(&binary, b"").expect("stand-in agent");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let mut op = with_worker_profile(spawn_op(&cwd, None, Some("spawn-ws"), "no-record"));
    if let AgentControlOp::Spawn {
        agent,
        command,
        args,
        profile,
        ..
    } = &mut op
    {
        *agent = "aider".into();
        *command = Some(binary.to_string_lossy().into_owned());
        args.clear();
        if let Some(profile) = profile {
            profile.permission = Some(ferryx_agent_control_proto::LaunchPermission::Supervised);
        }
    }

    let error = handle(server.remote_state(), op)
        .await
        .expect_err("no capability record");

    assert_eq!(control_wire_code(&error), "AGENT_LAUNCH_UNSUPPORTED");
    assert!(server
        .remote_state()
        .session_backend
        .list_sessions()
        .await
        .is_empty());
}

#[tokio::test]
async fn a_device_cannot_spawn_with_a_launch_profile() {
    let (_root, server, cwd) = spawn_fixture().await;
    let op = with_worker_profile(spawn_op(&cwd, None, Some("spawn-ws"), "device-profile"));

    let error = handle_as(server.remote_state(), op, "device-1", None)
        .await
        .expect_err("a device sets no profile");

    assert_eq!(control_wire_code(&error), "LAUNCH_PROFILE_REMOTE_REFUSED");
    assert!(server
        .remote_state()
        .session_backend
        .list_sessions()
        .await
        .is_empty());
}

#[tokio::test]
async fn spawn_an_unknown_agent_is_unsupported() {
    let (_root, server, cwd) = spawn_fixture().await;
    let mut op = spawn_op(&cwd, None, Some("spawn-ws"), "unknown-agent");
    if let AgentControlOp::Spawn { agent, .. } = &mut op {
        *agent = "nobody".into();
    }
    let error = handle(server.remote_state(), op)
        .await
        .expect_err("an unknown agent is refused");
    assert_eq!(error.code, ScopeErrorCode::Unsupported);
    assert_eq!(
        crate::agent_control::exit_code_for(control_wire_code(&error)),
        crate::agent_control::EXIT_REFUSED
    );
}

#[tokio::test]
async fn spawn_without_parent_or_workspace_is_invalid() {
    let (_root, server, cwd) = spawn_fixture().await;
    let error = handle(
        server.remote_state(),
        spawn_op(&cwd, None, None, "no-workspace"),
    )
    .await
    .expect_err("a root spawn needs a workspace");
    assert_eq!(error.code, ScopeErrorCode::InvalidRequest);
}

#[tokio::test]
async fn spawn_takes_the_parents_workspace_stores_lineage_and_announces_the_pane() {
    let (_root, server, cwd) = spawn_fixture().await;
    use futures_util::FutureExt as _;
    let outcome = std::panic::AssertUnwindSafe(async {
        let state = server.remote_state();
        let announced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&announced);
        state.set_desktop_event_sink(Arc::new(move |event, payload| {
            if event == AGENT_SPAWNED_EVENT {
                sink.lock().unwrap().push(payload);
            }
        }));
        let root = spawned_id(
            &handle(state, spawn_op(&cwd, None, Some("spawn-ws"), "root"))
                .await
                .expect("root spawn"),
        );
        let child_reply = handle(state, spawn_op(&cwd, Some(&root), None, "child"))
            .await
            .expect("child spawn");
        let child = spawned_id(&child_reply);
        assert_eq!(child_reply["session"]["parent"], serde_json::json!(root));
        assert_eq!(child_reply["session"]["depth"], 1);

        let services = state.machine_services.as_ref().unwrap();
        assert_eq!(
            services.sessions.lineage_for(&root),
            None,
            "a root pane has no lineage"
        );
        let lineage = services
            .sessions
            .lineage_for(&child)
            .expect("the child's lineage is stored");
        assert_eq!((lineage.parent.as_str(), lineage.depth), (root.as_str(), 1));

        let read = handle(
            state,
            AgentControlOp::Read {
                session_id: child.clone(),
            },
        )
        .await
        .expect("read the child");
        assert_eq!(
            read["session"]["workspaceId"], "spawn-ws",
            "the child inherits the parent's workspace"
        );
        assert_eq!(read["session"]["parent"], serde_json::json!(root));
        assert_eq!(read["session"]["depth"], 1);
        assert_eq!(read["session"]["ownership"], "delegated");
        let listed = handle(state, AgentControlOp::List).await.expect("list");
        let root_entry = listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["sessionId"] == root.as_str())
            .cloned()
            .expect("root listed");
        assert_eq!(root_entry["parent"], serde_json::Value::Null);
        assert_eq!(root_entry["depth"], 0);
        assert_eq!(root_entry["ownership"], "owner");

        let events = announced.lock().unwrap().clone();
        let child_event = events
            .iter()
            .find(|event| event["sessionId"] == child.as_str())
            .expect("the child is announced");
        assert_eq!(child_event["parentSessionId"], serde_json::json!(root));
        assert_eq!(child_event["workspaceId"], "spawn-ws");

        // A retry of the same request answers with the pane it already created.
        let again = handle(state, spawn_op(&cwd, Some(&root), None, "child"))
            .await
            .expect("retry");
        assert_eq!(spawned_id(&again), child);
    })
    .catch_unwind()
    .await;
    finish(&server, outcome).await;
}

/// D-A: a pane the hub launches (with a launch profile) and the panes it starts are the
/// supervisor's work. No desktop is told to open a tab for them, no layout waits for one, and no
/// listing a person reads names them; a pane started without a profile is announced as before.
#[tokio::test]
async fn a_hub_launch_is_not_announced_and_waits_for_no_tab() {
    let (_root, server, cwd) = spawn_fixture().await;
    use futures_util::FutureExt as _;
    let outcome = std::panic::AssertUnwindSafe(async {
        let state = server.remote_state();
        let announced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&announced);
        state.set_desktop_event_sink(Arc::new(move |event, payload| {
            if event == AGENT_SPAWNED_EVENT {
                sink.lock().unwrap().push(payload);
            }
        }));
        // Stand-in `claude` sleeper so `startup_agent_id` recognizes the agent on a profiled launch.
        let claude_bin = std::path::Path::new(&cwd).join(if cfg!(windows) {
            "claude.cmd"
        } else {
            "claude"
        });
        if cfg!(windows) {
            std::fs::write(&claude_bin, "@echo off\r\nping -n 120 127.0.0.1 >NUL\r\n")
                .expect("stand-in claude");
        } else {
            std::fs::write(&claude_bin, "#!/bin/sh\nexec sleep 120\n").expect("stand-in claude");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&claude_bin, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod");
            }
        }
        let mut hub_op = with_worker_profile(spawn_op(&cwd, None, Some("spawn-ws"), "hub"));
        if let AgentControlOp::Spawn { command, args, .. } = &mut hub_op {
            *command = Some(claude_bin.to_string_lossy().into_owned());
            args.clear();
        }
        let hub = spawned_id(&handle(state, hub_op).await.expect("the hub's launch"));
        let helper = spawned_id(
            &handle(state, spawn_op(&cwd, Some(&hub), None, "helper"))
                .await
                .expect("the worker's helper"),
        );
        let opened = spawned_id(
            &handle(state, spawn_op(&cwd, None, Some("spawn-ws"), "opened"))
                .await
                .expect("a pane without a profile"),
        );

        let announced: Vec<String> = announced
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| event["sessionId"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(announced, [opened.clone()]);
        let sessions = &state.machine_services.as_ref().unwrap().sessions;
        assert!(!sessions.shown_to_people(&hub));
        assert!(!sessions.shown_to_people(&helper));
        assert!(sessions.shown_to_people(&opened));
        #[cfg(feature = "hub")]
        {
            let fleet_ids: Vec<String> = crate::hub_runtime::local_fleet_sessions(state)
                .await
                .into_iter()
                .map(|s| s.session_ref.backend_session_id().to_owned())
                .collect();
            assert!(
                !fleet_ids.contains(&hub),
                "hidden hub pane leaked into fleet: {fleet_ids:?}"
            );
            assert!(
                !fleet_ids.contains(&helper),
                "hidden helper leaked into fleet: {fleet_ids:?}"
            );
            assert!(
                fleet_ids.contains(&opened),
                "user pane missing from fleet: {fleet_ids:?}"
            );
            assert!(crate::hub_runtime::local_fleet_session(state, &hub)
                .await
                .is_none());
            assert!(crate::hub_runtime::local_fleet_session(state, &helper)
                .await
                .is_none());
            assert!(crate::hub_runtime::local_fleet_session(state, &opened)
                .await
                .is_some());
        }
        for id in [&hub, &helper] {
            let continuity = server.session_service.pane_continuity_of(id);
            assert!(
                continuity.is_none_or(|continuity| continuity.awaits_tab_in.is_none()),
                "no layout waits for a tab of {id}"
            );
        }
    })
    .catch_unwind()
    .await;
    finish(&server, outcome).await;
}

#[tokio::test]
async fn spawn_depth_cap_refuses_a_grandchilds_child_with_spawn_limit() {
    let (_root, server, cwd) = spawn_fixture().await;
    use futures_util::FutureExt as _;
    let outcome = std::panic::AssertUnwindSafe(async {
        let state = server.remote_state();
        let root = spawned_id(
            &handle(state, spawn_op(&cwd, None, Some("spawn-ws"), "d-root"))
                .await
                .unwrap(),
        );
        let first = spawned_id(
            &handle(state, spawn_op(&cwd, Some(&root), None, "d-1"))
                .await
                .unwrap(),
        );
        let second_reply = handle(state, spawn_op(&cwd, Some(&first), None, "d-2"))
            .await
            .expect("depth 2 is allowed");
        assert_eq!(second_reply["session"]["depth"], 2);
        let second = spawned_id(&second_reply);
        let error = handle(state, spawn_op(&cwd, Some(&second), None, "d-3"))
            .await
            .expect_err("depth 3 is refused");
        assert_eq!(
            control_wire_code(&error),
            ferryx_agent_control_proto::SPAWN_LIMIT_CODE
        );
        assert_eq!(
            crate::agent_control::exit_code_for(control_wire_code(&error)),
            crate::agent_control::EXIT_REFUSED
        );
        match error_response(error) {
            crate::daemon::protocol::DaemonResponse::Error { code, .. } => {
                assert_eq!(code.as_deref(), Some("SPAWN_LIMIT"))
            }
            other => panic!("unexpected {other:?}"),
        }
    })
    .catch_unwind()
    .await;
    finish(&server, outcome).await;
}

#[tokio::test]
async fn spawn_child_cap_refuses_a_ninth_live_child() {
    let (_root, server, cwd) = spawn_fixture().await;
    use futures_util::FutureExt as _;
    let outcome = std::panic::AssertUnwindSafe(async {
        let state = server.remote_state();
        let root = spawned_id(
            &handle(state, spawn_op(&cwd, None, Some("spawn-ws"), "c-root"))
                .await
                .unwrap(),
        );
        let mut children = Vec::new();
        for index in 0..ferryx_agent_control_proto::SPAWN_MAX_CHILDREN {
            let reply = handle(
                state,
                spawn_op(&cwd, Some(&root), None, &format!("c-{index}")),
            )
            .await
            .expect("under the cap");
            children.push(spawned_id(&reply));
        }
        let error = handle(state, spawn_op(&cwd, Some(&root), None, "c-over"))
            .await
            .expect_err("the ninth is refused");
        assert_eq!(
            control_wire_code(&error),
            ferryx_agent_control_proto::SPAWN_LIMIT_CODE
        );
        // A retry of a request that already spawned answers with its pane even at the cap.
        let retried = handle(state, spawn_op(&cwd, Some(&root), None, "c-0"))
            .await
            .expect("a retry is not a new child");
        assert_eq!(spawned_id(&retried), children[0]);
        // The same request id asking for another agent or another parent is refused.
        let mut other_agent = spawn_op(&cwd, Some(&root), None, "c-1");
        if let AgentControlOp::Spawn { agent, .. } = &mut other_agent {
            *agent = "codex".into();
        }
        let conflict = handle(state, other_agent)
            .await
            .expect_err("another agent under a used request id");
        assert_eq!(control_wire_code(&conflict), "REQUEST_CONFLICT");
        let conflict = handle(state, spawn_op(&cwd, Some(&children[0]), None, "c-1"))
            .await
            .expect_err("another parent under a used request id");
        assert_eq!(control_wire_code(&conflict), "REQUEST_CONFLICT");
        assert_eq!(
            crate::agent_control::exit_code_for("REQUEST_CONFLICT"),
            crate::agent_control::EXIT_REFUSED
        );
        // A closed child frees its slot.
        let freed = children.pop().unwrap();
        server
            .terminal_service()
            .close_session(&freed)
            .await
            .unwrap();
        handle(state, spawn_op(&cwd, Some(&root), None, "c-again"))
            .await
            .expect("a freed slot admits one more");
    })
    .catch_unwind()
    .await;
    finish(&server, outcome).await;
}

#[tokio::test]
async fn spawn_on_a_draining_daemon_is_refused_as_draining_not_invalid() {
    let (_root, server, cwd) = spawn_fixture().await;
    server.handover_manager.force_draining_for_test();
    let error = handle(
        server.remote_state(),
        spawn_op(&cwd, None, Some("spawn-ws"), "draining"),
    )
    .await
    .expect_err("a draining daemon opens no pane");
    assert_eq!(control_wire_code(&error), "DAEMON_DRAINING");
    assert_ne!(error.code, ScopeErrorCode::InvalidRequest);
    assert_eq!(
        crate::agent_control::exit_code_for(control_wire_code(&error)),
        crate::agent_control::EXIT_REFUSED
    );
    match error_response(error) {
        crate::daemon::protocol::DaemonResponse::Error { code, .. } => {
            assert_eq!(code.as_deref(), Some("DAEMON_DRAINING"))
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(server
        .remote_state()
        .session_backend
        .list_sessions()
        .await
        .is_empty());
}

#[tokio::test]
async fn spawns_first_prompt_answers_to_the_spawns_request_id() {
    let (_root, server, cwd) = spawn_fixture().await;
    use futures_util::FutureExt as _;
    let outcome = std::panic::AssertUnwindSafe(async {
        let state = server.remote_state();
        let mut op = spawn_op(&cwd, None, Some("spawn-ws"), "briefed");
        if let AgentControlOp::Spawn { prompt, .. } = &mut op {
            *prompt = Some("do the thing".into());
        }
        let child = spawned_id(&handle(state, op).await.expect("spawn"));

        for request_id in ["briefed", "briefed:prompt"] {
            let reply = handle(
                state,
                AgentControlOp::TurnResult {
                    request_id: request_id.into(),
                },
            )
            .await
            .expect("turn result");
            assert_eq!(reply["sessionId"], child.as_str());
            assert_eq!(reply["result"]["status"], "running");
        }
    })
    .catch_unwind()
    .await;
    finish(&server, outcome).await;
}

/// A reply holds what the pane's agent wrote, so it is read under the pane's visibility rule: a
/// Mirror device is told a machine-only pane's turn does not exist, as its other reads are.
#[tokio::test]
async fn a_turn_result_is_read_only_by_a_device_that_may_see_its_pane() {
    let (_root, server, cwd) = spawn_fixture().await;
    use futures_util::FutureExt as _;
    let outcome = std::panic::AssertUnwindSafe(async {
        let state = server.remote_state();
        let mut op = spawn_op(&cwd, None, Some("spawn-ws"), "seen");
        if let AgentControlOp::Spawn { prompt, .. } = &mut op {
            *prompt = Some("do the thing".into());
        }
        let child = spawned_id(&handle(state, op).await.expect("spawn"));
        let bearer = |permission, mirror: bool| {
            let pin = if mirror {
                state.auth_manager.issue_mirror_test_grant(permission)
            } else {
                state
                    .auth_manager
                    .issue_test_grant(permission, crate::remote::auth::DeviceAccessScope::Machine)
                    .expect("machine pin")
            };
            let (token, device) = state
                .auth_manager
                .exchange_pairing_code(&pin, "reader")
                .expect("exchange");
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {token}").parse().expect("header"),
            );
            (headers, device.id)
        };
        let control = crate::remote::auth::DevicePermission::Control;
        let (mirror, mirror_id) = bearer(control, true);
        let (machine, machine_id) = bearer(control, false);
        // Agent control is on and allows both devices: what tells them apart is the pane rule.
        // With the switch off, every read is refused 403 before it (`authorize_agent_control`).
        state
            .set_agent_control(true, Vec::new())
            .expect("enable in memory");
        state
            .agent_control_policy
            .restrict_to([mirror_id, machine_id]);
        let turn = |headers: HeaderMap| {
            http_turn_result(
                State(Arc::clone(state)),
                headers,
                Ok(axum::extract::Query(TurnResultQuery {
                    request_id: "seen".into(),
                })),
            )
        };
        assert_eq!(turn(mirror.clone()).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(turn(machine).await.status(), StatusCode::OK);
        let read = http_session(State(Arc::clone(state)), mirror, AxumPath(child)).await;
        assert_eq!(read.status(), StatusCode::NOT_FOUND);
    })
    .catch_unwind()
    .await;
    finish(&server, outcome).await;
}

#[tokio::test]
async fn spawn_of_an_agent_that_is_not_installed_is_refused_before_any_pane() {
    let (_root, server, cwd) = spawn_fixture().await;
    let mut op = spawn_op(&cwd, None, Some("spawn-ws"), "missing-agent");
    if let AgentControlOp::Spawn { command, args, .. } = &mut op {
        *command = Some("ferryx-no-such-agent-binary".into());
        args.clear();
    }
    let error = handle(server.remote_state(), op)
        .await
        .expect_err("a missing command is refused");
    assert_eq!(
        control_wire_code(&error),
        ferryx_agent_control_proto::AGENT_NOT_INSTALLED_CODE
    );
    assert_eq!(error.code, ScopeErrorCode::Unsupported);
    assert_eq!(
        crate::agent_control::exit_code_for(control_wire_code(&error)),
        crate::agent_control::EXIT_REFUSED
    );
    assert!(
        server
            .remote_state()
            .session_backend
            .list_sessions()
            .await
            .is_empty(),
        "no pane was created"
    );
}

#[test]
fn a_launch_command_resolves_on_the_search_path_with_the_platforms_extensions() {
    let dir = tempfile::tempdir().unwrap();
    let file = if cfg!(windows) {
        "fake-agent.exe"
    } else {
        "fake-agent"
    };
    let path = dir.path().join(file);
    std::fs::write(&path, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let search = vec![dir.path().to_path_buf()];
    assert!(
        launch_command_resolves("fake-agent", &search),
        "the bare name resolves"
    );
    assert!(!launch_command_resolves("other-agent", &search));
    assert!(
        launch_command_resolves(path.to_str().unwrap(), &[]),
        "an existing path resolves"
    );
    assert!(!launch_command_resolves(
        dir.path().join("gone").to_str().unwrap(),
        &search
    ));
}

#[tokio::test]
async fn spawn_resolves_headless_machine_catalog_workspace_and_classifies_missing() {
    let (root_dir, server, cwd) = ferryx_foundation::blocking::run_blocking(|| {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("headless-proj");
        std::fs::create_dir_all(&project).unwrap();
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        let services = server.remote_state().machine_services.as_ref().unwrap();
        services
            .workspaces
            .register("project-headless", project.to_str().unwrap())
            .unwrap();
        let cwd = std::fs::canonicalize(&project)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        Ok((root, server, cwd))
    })
    .await
    .unwrap();
    use futures_util::FutureExt as _;
    let outcome = std::panic::AssertUnwindSafe(async {
        let state = server.remote_state();
        let missing = handle(
            state,
            spawn_op(&cwd, None, Some("project-missing"), "missing-ws"),
        )
        .await
        .expect_err("unregistered workspace must fail");
        assert_eq!(missing.code, ScopeErrorCode::NotFound);
        assert_eq!(control_wire_code(&missing), "NOT_FOUND");

        let root = spawned_id(
            &handle(
                state,
                spawn_op(&cwd, None, Some("project-headless"), "headless-root"),
            )
            .await
            .expect("machine-catalog workspace should spawn in headless daemon"),
        );
        let child = spawned_id(
            &handle(state, spawn_op(&cwd, Some(&root), None, "headless-child"))
                .await
                .expect("child spawn should inherit machine-catalog workspace"),
        );
        assert_ne!(root, child);
    })
    .catch_unwind()
    .await;
    finish(&server, outcome).await;
    drop(root_dir);
}

#[test]
fn every_agent_control_http_body_enforces_one_supervisor_id_wire_rule() {
    let overlong = "a".repeat(33);
    let bad_ids = [
        serde_json::json!(null),
        serde_json::json!(123),
        serde_json::json!(true),
        serde_json::json!([]),
        serde_json::json!({}),
        serde_json::json!(""),
        serde_json::json!("Work"),
        serde_json::json!("../x"),
        serde_json::json!("1abc"),
        serde_json::json!(overlong),
    ];

    assert_eq!(
        serde_json::from_value::<FenceBody>(serde_json::json!({"account": "a", "fence": 1}))
            .unwrap()
            .supervisor_id,
        None
    );
    assert_eq!(
        serde_json::from_value::<SendBody>(serde_json::json!({"text": "hi"}))
            .unwrap()
            .supervisor_id,
        None
    );
    assert_eq!(
        serde_json::from_value::<AnswerBody>(serde_json::json!({
            "promptId": "p1",
            "screenRevision": "r1",
            "answer": { "optionIndex": 0 }
        }))
        .unwrap()
        .supervisor_id,
        None
    );
    assert_eq!(
        serde_json::from_value::<StopBody>(serde_json::json!({}))
            .unwrap()
            .supervisor_id,
        None
    );
    assert_eq!(
        serde_json::from_value::<SpawnBody>(serde_json::json!({
            "agent": "codex",
            "cwd": "/tmp",
            "requestId": "req-1"
        }))
        .unwrap()
        .supervisor_id,
        None
    );

    assert_eq!(
        serde_json::from_value::<StopBody>(serde_json::json!({"supervisorId": "work"}))
            .unwrap()
            .supervisor_id
            .as_deref(),
        Some("work")
    );

    for bad in &bad_ids {
        assert!(
            serde_json::from_value::<FenceBody>(serde_json::json!({
                "account": "a",
                "fence": 1,
                "supervisorId": bad
            }))
            .is_err(),
            "FenceBody must refuse {bad}"
        );
        assert!(
            serde_json::from_value::<SendBody>(serde_json::json!({
                "text": "hi",
                "supervisorId": bad
            }))
            .is_err(),
            "SendBody must refuse {bad}"
        );
        assert!(
            serde_json::from_value::<AnswerBody>(serde_json::json!({
                "promptId": "p1",
                "screenRevision": "r1",
                "answer": { "optionIndex": 0 },
                "supervisorId": bad
            }))
            .is_err(),
            "AnswerBody must refuse {bad}"
        );
        assert!(
            serde_json::from_value::<StopBody>(serde_json::json!({
                "supervisorId": bad
            }))
            .is_err(),
            "StopBody must refuse {bad}"
        );
        assert!(
            serde_json::from_value::<SpawnBody>(serde_json::json!({
                "agent": "codex",
                "cwd": "/tmp",
                "requestId": "req-1",
                "supervisorId": bad
            }))
            .is_err(),
            "SpawnBody must refuse {bad}"
        );
    }
}

#[tokio::test]
async fn post_stop_with_invalid_body_stops_nothing_and_empty_body_still_works() {
    let session_id = "agent-control-stop-invalid-body";
    let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
    state
        .set_agent_control(true, Vec::new())
        .expect("enable in memory");
    let pin = state
        .auth_manager
        .issue_test_grant(
            crate::remote::auth::DevicePermission::Control,
            crate::remote::auth::DeviceAccessScope::Machine,
        )
        .expect("machine control pin");
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "hub")
        .expect("exchange");
    state.agent_control_policy.restrict_to([device.id]);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let router = crate::remote::server::create_remote_router(Arc::clone(&state));
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client");

    let invalid_bodies = [
        "not json".to_owned(),
        r#"{"supervisorId":null}"#.to_owned(),
        r#"{"supervisorId":123}"#.to_owned(),
        r#"{"supervisorId":true}"#.to_owned(),
        r#"{"supervisorId":[]}"#.to_owned(),
        format!(r#"{{"supervisorId":"{}"}}"#, "a".repeat(33)),
        r#"{"supervisorFence":"bad"}"#.to_owned(),
    ];

    for route in [
        format!("http://{addr}/api/v1/agent-control/sessions/{session_id}/stop"),
        format!("http://{addr}/api/v1/sessions/local:{session_id}/stop"),
    ] {
        for raw in &invalid_bodies {
            let response = client
                .post(&route)
                .bearer_auth(&token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(raw.clone())
                .send()
                .await
                .expect("stop response");
            assert_eq!(response.status().as_u16(), 400, "{route} body={raw}");
            let body: serde_json::Value = response.json().await.expect("json");
            assert_eq!(
                body["error"]["code"], "INVALID_REQUEST",
                "{route} body={raw} -> {body}"
            );
            assert_eq!(
                backend
                    .write_attempts
                    .load(std::sync::atomic::Ordering::SeqCst),
                0,
                "invalid stop body must stop nothing"
            );
        }
    }

    // Empty body still works on both routes.
    for (expected_writes, route) in [
        (
            1,
            format!("http://{addr}/api/v1/agent-control/sessions/{session_id}/stop"),
        ),
        (
            2,
            format!("http://{addr}/api/v1/sessions/local:{session_id}/stop"),
        ),
    ] {
        let response = client
            .post(&route)
            .bearer_auth(&token)
            .send()
            .await
            .expect("empty stop response");
        assert_eq!(response.status().as_u16(), 200, "{route}");
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            expected_writes,
            "{route} empty body must still stop"
        );
    }

    server.abort();
}

#[tokio::test]
async fn acknowledge_outcome_episode_runs_screen_mirror_ack_when_expected_episode_matches() {
    use crate::remote::backend::{OutcomeAckError, RemoteSessionBackend};

    struct MirrorBackend {
        session_id: String,
        hub: Arc<crate::terminal::TerminalOutputHub>,
        ack_calls: std::sync::atomic::AtomicUsize,
        cleared: std::sync::atomic::AtomicBool,
    }

    impl RemoteSessionBackend for MirrorBackend {
        fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
            Box::pin(async move { vec![self.session_id.clone()] })
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            Box::pin(async move {
                Ok(RemoteSessionDetails {
                    session_id: session_id.to_string(),
                    workspace_id: None,
                    worktree_label: None,
                    worktree_path: None,
                    running: true,
                    cols: 80,
                    rows: 24,
                    hub_owned: true,
                })
            })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            _session_id: &'a str,
            _after_sequence: Option<u64>,
        ) -> futures_util::future::BoxFuture<'a, Result<crate::terminal::SessionAttachment, String>>
        {
            Box::pin(async { Err("unused".into()) })
        }
        fn write_input<'a>(
            &'a self,
            _session_id: &'a str,
            _data: &'a [u8],
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn resize<'a>(
            &'a self,
            _session_id: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn signal<'a>(
            &'a self,
            _session_id: &'a str,
            _signal: crate::terminal::TerminalSignal,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn acknowledge_agent_outcome<'a>(
            &'a self,
            session_id: &'a str,
        ) -> futures_util::future::BoxFuture<'a, Result<(), OutcomeAckError>> {
            self.ack_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let hub = Arc::clone(&self.hub);
            let session_id = session_id.to_owned();
            let cleared = match hub.acknowledge_program_outcome(&session_id) {
                Some(None) => {
                    self.cleared
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }
                Some(Some(_)) => Ok(()),
                None => Err(OutcomeAckError::NoMirror),
            };
            Box::pin(async move { cleared })
        }
    }

    let session_id = "ack-mirror-episode";
    let hub = Arc::new(crate::terminal::TerminalOutputHub::new(64 * 1024));
    hub.register_session(session_id);
    assert!(hub.enable_program_status(session_id));
    hub.publish(session_id, b"\x1b]7501;done:id=t1:app=claude\x07".to_vec());

    let backend = Arc::new(MirrorBackend {
        session_id: session_id.to_string(),
        hub: Arc::clone(&hub),
        ack_calls: std::sync::atomic::AtomicUsize::new(0),
        cleared: std::sync::atomic::AtomicBool::new(false),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    let episode = state
        .agent_events
        .episode_id(session_id)
        .expect("completion episode");

    // Stale episode must NOT invoke ScreenMirror ack.
    acknowledge_outcome_episode(&state, session_id, Some("stale-episode"))
        .await
        .expect("stale ack succeeds cleanly");
    assert!(
        !state.agent_events.read_state(session_id),
        "stale episode keeps read state false"
    );
    assert_eq!(
        backend.ack_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "stale expected_episode must not call ScreenMirror ack"
    );

    // Matching expected_episode MUST invoke ScreenMirror ack and clear OSC 7501 done.
    acknowledge_outcome_episode(&state, session_id, Some(&episode))
        .await
        .expect("matching episode ack");
    assert!(state.agent_events.read_state(session_id));
    assert_eq!(
        backend.ack_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "matching expected_episode must call ScreenMirror ack"
    );
    assert!(
        backend.cleared.load(std::sync::atomic::Ordering::SeqCst),
        "ScreenMirror::acknowledge_program_status cleared done status"
    );
}

#[tokio::test]
async fn observe_entry_surfaces_triage_prompt_action_and_inbox_ask_secret() {
    use crate::agent_control::events::{PromptAction, TriageChange};
    use crate::agent_control::secret_seal::RecipientKey;
    use crate::agent_control::{AskHold, AskPayload, AskSecretRequest, TriageState};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use ferryx_hub::supervisor::panel_contract::PromptOrigin;

    let session_id = "observe-triage-inbox";
    let (_backend, state, _dir) = team_pane(session_id);

    // 1. Open a blocking secret ask so refresh_asks caches InboxSecret in open_ask_items.
    let team = team_machine(&state).await.expect("team machine");
    let key = RecipientKey::generate();
    let secret_hold = AskHold {
        blocking: true,
        replace_key: Some("gh-token".into()),
        secret_request: Some(AskSecretRequest {
            secret_name: "GITHUB_TOKEN".into(),
            ephemeral_pubkey_b64: key.public_b64(),
            machine_attach_pubkey_b64: STANDARD.encode([9u8; 32]),
        }),
    };
    // The ask announces itself after its refresh of open_ask_items.
    let announced = Arc::new(tokio::sync::Notify::new());
    let announce = Arc::clone(&announced);
    state.set_desktop_event_sink(Arc::new(move |event: &str, payload: serde_json::Value| {
        if event == SUPERVISOR_CHANGED_EVENT && payload["sessionId"] == session_id {
            announce.notify_one();
        }
    }));
    let state_bg = Arc::clone(&state);
    let mut secret_task = tokio::spawn(async move {
        team_ask(
            &state_bg,
            AskPayload {
                request_id: "ask-secret-obs".into(),
                session_id: session_id.into(),
                question: "Enter token".into(),
                options: Vec::new(),
                expires_at_ms: None,
                hold: secret_hold,
                deliver_to_session: false,
                expected_conversation_id: None,
            },
            secret_hold_clone_for_test(&key),
        )
        .await
    });
    fn secret_hold_clone_for_test(key: &RecipientKey) -> AskHold {
        AskHold {
            blocking: true,
            replace_key: Some("gh-token".into()),
            secret_request: Some(AskSecretRequest {
                secret_name: "GITHUB_TOKEN".into(),
                ephemeral_pubkey_b64: key.public_b64(),
                machine_attach_pubkey_b64: STANDARD.encode([9u8; 32]),
            }),
        }
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            () = announced.notified() => {}
            ended = &mut secret_task => panic!("the held ask ended early: {ended:?}"),
        }
    })
    .await
    .expect("the open ask is announced");
    assert!(team.open_ask_items.lock().contains_key(session_id));

    // 2. Seed an episode, triage mark, and PromptAction.
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    let episode = state.agent_events.episode_id(session_id).expect("episode");
    let triage = state
        .agent_events
        .apply_triage(
            session_id,
            &TriageChange {
                state: TriageState::Snoozed,
                snooze_until_ms: Some(9_999_999_999_999),
                expected_episode: Some(episode.clone()),
                expected_revision: None,
            },
            1_000,
        )
        .expect("apply triage");
    state.agent_events.set_prompt_action(
        session_id,
        &episode,
        PromptAction::ToolApproval {
            tool_name: "bash".into(),
            summary: "cargo test".into(),
        },
    );

    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.to_string(),
        },
    )
    .await
    .expect("read");
    let session = &read["session"];
    assert_eq!(session["snoozeUntilMs"], 9_999_999_999_999u64);
    assert_eq!(session["triageRevision"], triage.revision());
    assert_eq!(session["promptAction"]["episodeId"], episode);
    assert_eq!(session["promptAction"]["action"]["type"], "toolApproval");
    assert_eq!(session["pending"]["origin"], "inboxSecret");
    assert_eq!(session["pending"]["replaceKey"], "gh-token");
    assert_eq!(session["pending"]["blocking"], true);
    assert_eq!(session["pending"]["secretMeta"]["name"], "GITHUB_TOKEN");

    let labels = std::collections::HashMap::from([("local".to_string(), "Local".to_string())]);
    let fleet = ferryx_hub::fleet::merge_sessions(
        &labels,
        &[ferryx_hub::fleet::InventoryEntry {
            host_id: "local".into(),
            sessions: vec![session.clone()],
            error: None,
            stale: false,
        }],
        2_000,
    );
    assert_eq!(fleet.len(), 1);
    assert_eq!(fleet[0].snooze_until_ms, Some(9_999_999_999_999));
    assert_eq!(fleet[0].triage_revision, Some(triage.revision()));
    let prompt = fleet[0].pending_prompt.as_ref().expect("pending prompt");
    assert_eq!(prompt.origin, PromptOrigin::InboxSecret);
    assert_eq!(prompt.replace_key.as_deref(), Some("gh-token"));
    assert!(prompt.blocking);
    assert_eq!(
        prompt.secret_meta.as_ref().map(|m| m.name.as_str()),
        Some("GITHUB_TOKEN")
    );

    secret_task.abort();
}

#[tokio::test]
async fn agent_control_acknowledge_clears_push_only_when_episode_matches() {
    let session_id = "ack-push-match";
    let (_backend, state) = pane(session_id, "$ ");
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    let episode = state
        .agent_events
        .episode_id(session_id)
        .expect("completion episode");

    state.decision_gate.admit(
        session_id,
        "p-held",
        false,
        false,
        std::time::Instant::now(),
    );

    // Stale episode must NOT clear the held push state.
    handle(
        &state,
        AgentControlOp::Acknowledge {
            session_id: session_id.into(),
            expected_episode: Some("stale-episode".into()),
        },
    )
    .await
    .expect("stale ack succeeds without clearing");
    assert!(!state.agent_events.read_state(session_id));

    // Matching episode marks read AND invokes state.acknowledge_push().
    handle(
        &state,
        AgentControlOp::Acknowledge {
            session_id: session_id.into(),
            expected_episode: Some(episode),
        },
    )
    .await
    .expect("matching ack succeeds");
    assert!(state.agent_events.read_state(session_id));
    assert!(
        !state.decision_gate.left_needs_you(session_id),
        "matching AgentControlOp::Acknowledge must clear held push state via acknowledge_push"
    );
}

#[tokio::test]
async fn read_and_list_emit_turn_duration_ms_after_working_completion() {
    let session_id = "turn-duration-read-list";
    let (_backend, state) = pane(session_id, "$ ");

    state.agent_events.publish(reading(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    let during_work = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.into(),
        },
    )
    .await
    .expect("read while working");
    assert!(during_work["session"].get("turnDurationMs").is_none());

    let mut done = reading(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    );
    done.outcome = Some(crate::daemon::protocol::AgentOutcome::Done);
    state.agent_events.publish(done);

    let after_done = handle(
        &state,
        AgentControlOp::Read {
            session_id: session_id.into(),
        },
    )
    .await
    .expect("read after completion");
    assert!(
        after_done["session"]["turnDurationMs"].as_u64().is_some(),
        "Read must emit turnDurationMs after Working -> Idle(Done): {after_done}"
    );

    let listed = handle(&state, AgentControlOp::List)
        .await
        .expect("list after completion");
    let entry = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["sessionId"] == session_id)
        .expect("listed session");
    assert_eq!(
        entry["turnDurationMs"],
        after_done["session"]["turnDurationMs"]
    );

    // Stale episode returns Ok(false); matching episode returns Ok(true).
    let episode = state
        .agent_events
        .episode_id(session_id)
        .expect("completion episode");
    assert!(
        !acknowledge_outcome_episode(&state, session_id, Some("stale-ep"))
            .await
            .unwrap()
    );
    assert!(
        acknowledge_outcome_episode(&state, session_id, Some(&episode))
            .await
            .unwrap()
    );
}

/// A hub that stopped after its instruction was typed, and a daemon whose turn store has since
/// dropped that record: the daemon cannot say the id never arrived, so nothing is typed again.
mod hub_turn_store_restart {
    use std::sync::Arc;

    use ferryx_agent_control::turn_result::TurnResultStore;
    use ferryx_hub::agent_control::{AgentControl, AgentOp, Delivery, WorkerSend, LOCAL_HOST_ID};
    use ferryx_hub::goals::contract::RequirementSpec;
    use ferryx_hub::storage::WriteTx;
    use ferryx_hub::supervisor::delivery::Revocations;
    use ferryx_hub::supervisor::dispatcher::Dispatcher;
    use ferryx_hub::supervisor::receipts::{SettleNotice, WorkerTransport};
    use ferryx_hub::supervisor::run_queue::RunQueue;
    use ferryx_hub::supervisor::{
        provision_owner, AdmitRequest, BoundSession, ChannelProvider, ExecutionKind,
        ExecutionTarget, SupervisorRuntime,
    };
    use ferryx_hub_work::store::{self, Context, NewGoal};
    use ferryx_hub_work::BlockKind;
    use tokio::sync::Notify;

    use super::*;

    const PANE: &str = "team-restart";
    const INSTRUCTION: &str = "ship the restart check";
    /// The records a daemon keeps (`MAX_RECORDS` of its turn result store).
    const KEPT: u64 = 512;

    fn turn_store(dir: &std::path::Path) -> TurnResultStore {
        TurnResultStore::open(dir.join("turn-results.v1.json"))
            .expect("turn store")
    }

    /// Types into the daemon's pane and never answers: the hub stops while it waits.
    struct StopsAfterTyping {
        gateway: Arc<RemoteGatewayState>,
        typed: Notify,
        request_id: std::sync::Mutex<Option<String>>,
    }

    #[async_trait::async_trait]
    impl WorkerTransport for StopsAfterTyping {
        async fn deliver(&self, send: &WorkerSend, _settled: SettleNotice) -> Delivery {
            handle(
                &self.gateway,
                AgentControlOp::Send {
                    session_id: send.session_id.clone(),
                    text: send.text.clone(),
                    request_id: Some(send.request_id.clone()),
                    expected_conversation_id: None,
                    receipt: true,
                },
            )
            .await
            .expect("typed");
            *self.request_id.lock().expect("request id") = Some(send.request_id.clone());
            self.typed.notify_one();
            std::future::pending().await
        }
    }

    /// The hub's way to the daemon: `CloseRequest` is answered by the daemon itself.
    struct Daemon(Arc<RemoteGatewayState>);

    #[async_trait::async_trait]
    impl AgentControl for Daemon {
        async fn execute(
            &self,
            _host: Option<&str>,
            op: AgentOp,
        ) -> ferryx_hub::error::Result<serde_json::Value> {
            let AgentOp::CloseRequest { request_id, age_ms } = op else {
                return Ok(serde_json::json!({ "sessions": [{ "sessionId": PANE }] }));
            };
            handle(&self.0, AgentControlOp::CloseRequest { request_id, age_ms })
                .await
                .map_err(|error| ferryx_hub::error::HubError::Message(error.message))
        }
    }

    fn dispatcher(
        pool: &sqlx::SqlitePool,
        gateway: &Arc<RemoteGatewayState>,
        worker: &Arc<StopsAfterTyping>,
    ) -> Dispatcher {
        let runtime = SupervisorRuntime::of_test_thread();
        Dispatcher::new(
            pool.clone(),
            Arc::clone(&runtime),
            Arc::new(Daemon(Arc::clone(gateway))),
            RunQueue::new(pool.clone(), runtime),
            LOCAL_HOST_ID,
        )
        .with_pty_worker(Arc::clone(worker) as Arc<dyn WorkerTransport>)
    }

    /// One admitted goal whose owner chose the pane `PANE`.
    async fn admitted(pool: &sqlx::SqlitePool) -> String {
        let (identity, project, _) = provision_owner(
            pool,
            "owner",
            "project",
            "repo",
            LOCAL_HOST_ID,
            "/tmp/.git",
        )
        .await
        .expect("owner");
        let request = AdmitRequest {
            supervisor_id: identity.supervisor_id,
            owner_principal: "owner".to_owned(),
            source_adapter: ChannelProvider::CLI,
            source_message_id: "m1".to_owned(),
            body: INSTRUCTION.to_owned(),
            project_id: project.project_id,
            channel_binding_id: None,
            target: ExecutionTarget {
                kind: ExecutionKind::Pty,
                host_id: LOCAL_HOST_ID.to_owned(),
            },
            title: "title".to_owned(),
            cwd: "/tmp".to_owned(),
            instruction: INSTRUCTION.to_owned(),
            requirements: vec![RequirementSpec {
                id: "r1".to_owned(),
                text: "it works".to_owned(),
                verifier: "owner".to_owned(),
            }],
            mode: ferryx_hub::goals::types::GoalMode::Full,
            turn_limit: 3,
            operation_grant: Vec::new(),
        };
        let session = BoundSession {
            host_id: LOCAL_HOST_ID.to_owned(),
            session_id: PANE.to_owned(),
        };
        let goal_id = uuid::Uuid::new_v4();
        let new = NewGoal {
            request: &request,
            goal_id,
            source_message_id: "m1",
            done_signals: "[]",
            session: Some(&session),
            observed: false,
            blocks: Vec::new(),
        };
        let revocations = Revocations::default();
        let context = Context {
            revocations: &revocations,
            now_ms: 1,
            delivery: None,
        };
        let mut tx = pool.begin_write().await.expect("transaction");
        store::admit_in(&mut tx, &context, &new)
            .await
            .expect("admitted");
        tx.commit().await.expect("commit");
        goal_id.to_string()
    }

    #[tokio::test]
    async fn a_send_whose_record_was_dropped_is_unknown_after_a_restart_and_typed_once() {
        let (backend, gateway, dir) = team_pane(PANE);
        gateway.agent_events.publish(reading(
            PANE,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        let pool = ferryx_hub::storage::memory().await.expect("hub database");
        let goal = admitted(&pool).await;
        let worker = Arc::new(StopsAfterTyping {
            gateway: Arc::clone(&gateway),
            typed: Notify::new(),
            request_id: Default::default(),
        });

        // The hub stops: its dispatch is dropped before it can record what became of it.
        let hub = dispatcher(&pool, &gateway, &worker);
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::select! {
                results = hub.drain() => panic!("the send was not held: {results:?}"),
                () = worker.typed.notified() => {}
            }
        })
        .await
        .expect("the instruction was typed");
        drop(hub);
        let request_id = worker
            .request_id
            .lock()
            .expect("request id")
            .clone()
            .expect("a request id");

        // Later messages push the record out of the daemon's store.
        let mut turns = turn_store(dir.path());
        let typed = turns.get(&request_id).expect("recorded").clone();
        for index in 1..=KEPT {
            let mut later = typed.clone();
            later.request_id = format!("later-{index}");
            later.typed = None;
            later.created_at_ms = typed.created_at_ms + index;
            turns.record(later).expect("recorded");
        }
        assert!(turn_store(dir.path()).get(&request_id).is_none());

        let restarted = dispatcher(&pool, &gateway, &worker);
        restarted.sweep().await;
        restarted.sweep().await;
        restarted.drain().await;

        let mut conn = pool.acquire().await.expect("connection");
        let work = store::load(&mut conn, &goal).await.expect("goal");
        assert!(work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
        let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM work_outbox WHERE goal_id = ?")
            .bind(&goal)
            .fetch_one(&mut *conn)
            .await
            .expect("notices");
        assert_eq!(notices, 1);
        let writes = backend.writes.lock().expect("writes").concat();
        let typed = String::from_utf8_lossy(&writes);
        assert_eq!(typed.matches(INSTRUCTION).count(), 1, "{typed:?}");
    }
}
