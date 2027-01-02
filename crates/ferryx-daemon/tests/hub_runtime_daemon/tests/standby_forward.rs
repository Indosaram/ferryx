//! The standby forwarding table against the holder_link fake: every row goes to the holder
//! exactly once in the holder's names, local rows stay here, and refusals keep their codes.
use super::*;
use crate::daemon::protocol::{
    SupervisorDispatchAction, SupervisorEngineAction, SupervisorGoalAction, SupervisorReadAction,
    SupervisorSetupAction,
};
use crate::hub_runtime::holder_forward::{
    holder_response_via, holder_snapshot, respond, HolderRoute,
};
use crate::hub_runtime::holder_link::tests::{holder, FakeAccount, FakeHosts};
use crate::hub_runtime::holder_link::{Holder, HolderLink};
use crate::paired_host::client::ClientError;

const AIR_ON_PRO: &str = "https://relay.pro.test/host/mach-air";
const WIN_ON_PRO: &str = "https://relay.pro.test/host/mach-win";
const LINUX_ON_PRO: &str = "https://relay.pro.test/host/mach-linux";

/// This machine's paired-host id for the holder (Laptop B, `mach-b`).
fn pro() -> String {
    paired_host("mach-b").host_id
}

/// This machine's id for the Windows box both machines paired.
fn win_on_air() -> String {
    paired_host("mach-win").host_id
}

fn holder_snapshot_reply() -> Value {
    json!({
        "hub": { "role": "holder" },
        "lanes": [{ "laneKey": "l1" }],
        "watched": [{ "sessionRef": "local:w1" }, { "sessionRef": format!("{AIR_ON_PRO}:a1") }],
        "actions": [],
        "supervisor": { "goals": 1 },
        "selfHostIdOnHolder": AIR_ON_PRO,
        "hostMachines": { AIR_ON_PRO: "mach-air", WIN_ON_PRO: "mach-win", LINUX_ON_PRO: "mach-linux" },
    })
}

/// Air on standby, paired to the holder and to the Windows box.
struct Standby {
    link: HolderLink,
    hosts: FakeHosts,
    account: FakeAccount,
    holder: Holder,
}

impl Standby {
    fn paired() -> Self {
        let hosts = FakeHosts::default();
        hosts
            .hosts
            .lock()
            .extend([paired_host("mach-b"), paired_host("mach-win")]);
        Self {
            link: HolderLink::new(),
            hosts,
            account: FakeAccount {
                session: true,
                grants: parking_lot::Mutex::new(Vec::new()),
            },
            holder: holder(),
        }
    }

    /// Paired, with the holder's names already read (the desktop's first snapshot).
    async fn seeded() -> Self {
        let standby = Self::paired();
        standby
            .hosts
            .replies
            .lock()
            .push_back(Ok(holder_snapshot_reply()));
        let answer = standby
            .respond(&DaemonRequest::SupervisorReadV1 {
                request: SupervisorReadAction::Snapshot,
                supervisor_id: None,
            })
            .await;
        assert!(
            matches!(answer, Some(DaemonResponse::SupervisorReadV1Ok { .. })),
            "{answer:?}"
        );
        standby.hosts.sent.lock().clear();
        standby
    }

    fn route(&self) -> HolderRoute<'_> {
        HolderRoute {
            link: &self.link,
            holder: &self.holder,
            hosts: &self.hosts,
            account: &self.account,
        }
    }

    async fn respond(&self, request: &DaemonRequest) -> Option<DaemonResponse> {
        respond(&self.route(), request).await
    }

    fn sent(&self) -> Vec<Value> {
        self.hosts
            .sent
            .lock()
            .iter()
            .map(|(_, body)| body.clone())
            .collect()
    }
}

fn agent_control(host_id: Option<&str>, request: AgentControlOp) -> DaemonRequest {
    DaemonRequest::AgentControl {
        request,
        host_id: host_id.map(str::to_owned),
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    }
}

fn answer_op(session_id: &str) -> AgentControlOp {
    AgentControlOp::Answer {
        session_id: session_id.into(),
        prompt_id: "p1".into(),
        screen_revision: "rev-1".into(),
        answer: ReferencePromptAnswer {
            option_index: Some(1),
            ..Default::default()
        },
        request_id: Some("req-1".into()),
    }
}

/// Every row of the forwarding table produces exactly one paired call, of the right kind, and
/// the daemon answer the desktop already expects for that request.
#[tokio::test]
async fn every_forwarding_table_row_is_sent_to_the_holder_exactly_once() {
    let standby = Standby::seeded().await;
    let read = |request| DaemonRequest::SupervisorReadV1 {
        request,
        supervisor_id: None,
    };
    let setup = |request| DaemonRequest::SupervisorSetup {
        request,
        supervisor_id: None,
    };
    let rows: Vec<(&str, DaemonRequest, &str, &str)> = vec![
        ("panel", read(SupervisorReadAction::Panel), "read", "panel"),
        ("prs", read(SupervisorReadAction::Prs), "read", "prs"),
        (
            "conversation",
            read(SupervisorReadAction::Conversation {
                project_id: "p".into(),
                after: None,
            }),
            "read",
            "conversation",
        ),
        (
            "memory",
            read(SupervisorReadAction::Memory),
            "read",
            "memory",
        ),
        (
            "transcript",
            read(SupervisorReadAction::Transcript { cursor: Some(4) }),
            "read",
            "transcript",
        ),
        (
            "converse",
            DaemonRequest::SupervisorConverseV1 {
                text: "hi".into(),
                mentions: Vec::new(),
                request_id: "r1".into(),
                question_id: None,
                supervisor_id: None,
            },
            "converse",
            "",
        ),
        (
            "set paused",
            DaemonRequest::SupervisorSetPaused {
                lane_key: "l1".into(),
                paused: true,
                supervisor_id: None,
            },
            "control",
            "setPaused",
        ),
        (
            "global pause",
            DaemonRequest::SupervisorGlobalPause {
                paused: true,
                supervisor_id: None,
            },
            "control",
            "globalPause",
        ),
        (
            "goal",
            DaemonRequest::SupervisorGoal {
                request: SupervisorGoalAction::Show {
                    lane_key: "l1".into(),
                },
                supervisor_id: None,
            },
            "control",
            "goal",
        ),
        (
            "hand over",
            DaemonRequest::SupervisorHandOver {
                host_id: pro(),
                session_id: "s1".into(),
                instruction: "finish it".into(),
                supervisor_id: None,
            },
            "control",
            "handOver",
        ),
        (
            "answer",
            agent_control(Some(&pro()), answer_op("s9")),
            "control",
            "team",
        ),
        (
            "stop",
            agent_control(
                Some(&pro()),
                AgentControlOp::Stop {
                    session_id: "s9".into(),
                    request_id: None,
                },
            ),
            "control",
            "team",
        ),
        (
            "team",
            agent_control(
                Some(&pro()),
                AgentControlOp::Send {
                    expected_conversation_id: None,
                    session_id: "s9".into(),
                    text: "go".into(),
                    request_id: None,
                    receipt: false,
                },
            ),
            "control",
            "team",
        ),
        (
            "undo",
            DaemonRequest::SupervisorActionUndo {
                id: 3,
                supervisor_id: None,
            },
            "control",
            "undo",
        ),
        (
            "setup status",
            setup(SupervisorSetupAction::Status),
            "control",
            "setup",
        ),
        (
            "setup run",
            setup(SupervisorSetupAction::Run {
                import_memory: false,
                projects: Vec::new(),
            }),
            "control",
            "setup",
        ),
        (
            "project memory",
            setup(SupervisorSetupAction::ProjectMemory),
            "control",
            "setup",
        ),
        (
            "set project memory",
            setup(SupervisorSetupAction::SetProjectMemory {
                repo_identity: "repo".into(),
                enabled: true,
            }),
            "control",
            "setup",
        ),
        (
            "adopt all",
            setup(SupervisorSetupAction::AdoptAll),
            "control",
            "setup",
        ),
        (
            "settings",
            DaemonRequest::SupervisorSettings {
                enabled: Some(true),
                supervisor_id: None,
            },
            "control",
            "settings",
        ),
        (
            "engine",
            DaemonRequest::SupervisorEngine {
                request: SupervisorEngineAction::Status,
                supervisor_id: None,
            },
            "control",
            "engine",
        ),
        (
            "dispatch",
            DaemonRequest::SupervisorDispatch {
                request: SupervisorDispatchAction::Status {
                    goal_id: "g1".into(),
                },
                supervisor_id: None,
            },
            "control",
            "dispatch",
        ),
    ];
    for (row, request, kind, tag) in rows {
        standby.hosts.sent.lock().clear();
        // The rows whose desktop reply carries a field of the holder's answer get it.
        match row {
            "set paused" => standby
                .hosts
                .replies
                .lock()
                .push_back(Ok(json!({ "paused": true }))),
            "hand over" => standby
                .hosts
                .replies
                .lock()
                .push_back(Ok(json!({ "goalId": "g-1" }))),
            _ => {}
        }
        let answer = standby
            .respond(&request)
            .await
            .unwrap_or_else(|| panic!("{row}: not forwarded"));
        assert!(
            !matches!(answer, DaemonResponse::Error { .. }),
            "{row}: {answer:?}"
        );
        let sent = standby.sent();
        assert_eq!(
            sent.len(),
            1,
            "{row}: exactly one paired call, got {sent:?}"
        );
        let body = &sent[0][kind];
        assert!(!body.is_null(), "{row}: a {kind} call, got {sent:?}");
        match kind {
            "read" => assert_eq!(body["view"], tag, "{row}"),
            "control" => assert_eq!(body["action"], tag, "{row}"),
            _ => assert_eq!(body["requestId"], "r1", "{row}"),
        }
    }

    // The snapshot row: one read, whose answer becomes the names for the calls after it.
    standby.hosts.sent.lock().clear();
    standby
        .hosts
        .replies
        .lock()
        .push_back(Ok(holder_snapshot_reply()));
    let answer = standby.respond(&read(SupervisorReadAction::Snapshot)).await;
    let Some(DaemonResponse::SupervisorReadV1Ok { value }) = answer else {
        panic!("snapshot: {answer:?}")
    };
    assert_eq!(
        standby.sent(),
        vec![json!({ "read": { "view": "snapshot" } })]
    );
    assert_eq!(
        value["watched"][0]["sessionRef"],
        format!("{}:w1", pro()),
        "the holder's pane in this machine's names"
    );
    assert_eq!(
        value["watched"][1]["sessionRef"], "local:a1",
        "this machine's pane is local"
    );
}

/// Fleet and Role, agent control of this machine's panes or of a machine it paired itself, a
/// fenced supervisor request, lane lifecycle and supervisor requests never take this path.
#[tokio::test]
async fn local_rows_stay_local_on_a_standby() {
    let standby = Standby::seeded().await;
    let fenced = DaemonRequest::AgentControl {
        request: AgentControlOp::Stop {
            session_id: "s1".into(),
            request_id: None,
        },
        host_id: Some(pro()),
        supervisor_fence: Some(7),
        supervisor_account: Some("acct".into()),
        supervisor_id: None,
    };
    let local = [
        DaemonRequest::SupervisorReadV1 {
            request: SupervisorReadAction::Fleet,
            supervisor_id: None,
        },
        DaemonRequest::SupervisorReadV1 {
            request: SupervisorReadAction::Role,
            supervisor_id: None,
        },
        agent_control(None, answer_op("air-pane")),
        agent_control(None, triage_op()),
        agent_control(Some(&win_on_air()), triage_op()),
        agent_control(
            Some(&win_on_air()),
            AgentControlOp::Stop {
                session_id: "w1".into(),
                request_id: None,
            },
        ),
        fenced,
        DaemonRequest::LaneLifecycle {
            operation: "read".into(),
            body: json!({}),
            supervisor_id: None,
        },
        DaemonRequest::SupervisorRequestV1 {
            envelope: json!({}),
            cli: true,
            mcp: false,
            supervisor_id: None,
        },
    ];
    for request in local {
        assert!(standby.respond(&request).await.is_none(), "{request:?}");
    }
    assert!(standby.sent().is_empty(), "nothing went to the holder");
}

/// On the holder and on an unleased daemon nothing is forwarded: the request runs here.
#[tokio::test]
async fn a_holder_or_unleased_daemon_answers_every_request_itself() {
    let server = DaemonServer::new();
    let request = DaemonRequest::SupervisorGlobalPause {
        paused: true,
        supervisor_id: None,
    };
    set_lease_gate(None);
    assert!(
        holder_response(server.remote_state(), &request, false)
            .await
            .is_none(),
        "unleased"
    );
    set_lease_gate(Some(
        Arc::new(FakeLease::new(true, false)) as Arc<dyn LeaseGate>
    ));
    assert!(
        holder_response(server.remote_state(), &request, false)
            .await
            .is_none(),
        "holder"
    );
    // A pane process on a standby pauses no lane through the holder: the local refusal stands.
    set_lease_gate(Some(
        Arc::new(FakeLease::new(false, false)) as Arc<dyn LeaseGate>
    ));
    let pause = DaemonRequest::SupervisorSetPaused {
        lane_key: "l1".into(),
        paused: true,
        supervisor_id: None,
    };
    assert!(
        holder_response(server.remote_state(), &pause, true)
            .await
            .is_none(),
        "pane peer"
    );
    set_lease_gate(None);
}

/// A pane process's agent control of a holder pane never rides the holder's supervisor routes:
/// nothing is sent and the request falls through to the paired agent-control path the holder's
/// agent-control switch gates. The owner's same request is sent once, as Team.
#[tokio::test]
async fn pane_origin_agent_control_never_rides_the_peer_route() {
    let standby = Standby::seeded().await;
    let server = DaemonServer::new();
    let stop = agent_control(
        Some(&pro()),
        AgentControlOp::Stop {
            session_id: "s9".into(),
            request_id: None,
        },
    );
    let pane = holder_response_via(&standby.route(), server.remote_state(), &stop, true).await;
    assert!(pane.is_none(), "pane peer: {pane:?}");
    assert!(
        standby.sent().is_empty(),
        "a pane process sends nothing to the holder"
    );

    let owner = holder_response_via(&standby.route(), server.remote_state(), &stop, false).await;
    assert!(
        matches!(owner, Some(DaemonResponse::AgentControlOk { .. })),
        "owner: {owner:?}"
    );
    let sent = standby.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["control"]["action"], "team");
    assert_eq!(sent[0]["control"]["operation"]["op"], "stop");
}

fn team_op(body: Value) -> AgentControlOp {
    serde_json::from_value(body).expect("a team operation")
}

fn triage_op() -> AgentControlOp {
    team_op(json!({ "op": "triage", "requestId": "t1", "sessionId": "s9", "state": "done" }))
}

/// The panel's triage and held-draft clear of a holder pane carry the holder's host id (the
/// `hostId` envelope): each reaches the holder once as Team, with its own `local` host and the
/// bare backend session id.
#[tokio::test]
async fn team_triage_and_draft_clear_of_a_holder_pane_reach_the_holder_once() {
    let standby = Standby::seeded().await;
    let clear = team_op(
        json!({ "op": "clearUnknownDraft", "requestId": "c1", "sessionId": "s9", "draftRequestId": "d1" }),
    );
    let send = AgentControlOp::Send {
        expected_conversation_id: None,
        session_id: "s9".into(),
        text: "carry on".into(),
        request_id: Some("t2".into()),
        receipt: false,
    };
    for (op, name) in [
        (send, "send"),
        (triage_op(), "triage"),
        (clear, "clearUnknownDraft"),
    ] {
        standby.hosts.sent.lock().clear();
        let answer = standby.respond(&agent_control(Some(&pro()), op)).await;
        assert!(
            matches!(answer, Some(DaemonResponse::AgentControlOk { .. })),
            "{name}: {answer:?}"
        );
        let sent = standby.sent();
        assert_eq!(sent.len(), 1, "{name}: {sent:?}");
        assert_eq!(sent[0]["control"]["action"], "team");
        assert_eq!(sent[0]["control"]["hostId"], "local");
        assert_eq!(sent[0]["control"]["operation"]["op"], name);
        assert_eq!(sent[0]["control"]["operation"]["sessionId"], "s9");
    }
}

/// An inbox answer names its ask, never a pane: an ask this machine's inbox holds is answered
/// here, and one it does not hold (the holder's panel showed it) goes to the holder once.
#[tokio::test]
async fn an_inbox_answer_this_machine_does_not_hold_goes_to_the_holder() {
    let standby = Standby::seeded().await;
    let server = DaemonServer::new();
    let dir = tempfile::tempdir().expect("temp dir");
    crate::remote::server::agent_control_service::use_team_machine_store_for_test(
        server.remote_state(),
        dir.path().join("team-machine-state.v1.json"),
    );
    let answer = |ask_id: &str| {
        agent_control(
            None,
            team_op(
                json!({ "op": "inboxAnswer", "requestId": "a1", "askId": ask_id, "answer": "yes" }),
            ),
        )
    };
    let held = crate::remote::server::agent_control_service::open_ask_for_test(
        server.remote_state(),
        "air-pane",
    )
    .await;
    let here = holder_response_via(
        &standby.route(),
        server.remote_state(),
        &answer(&held),
        false,
    )
    .await;
    assert!(
        here.is_none(),
        "an ask held here is answered here: {here:?}"
    );
    assert!(standby.sent().is_empty(), "nothing went to the holder");

    let forwarded = holder_response_via(
        &standby.route(),
        server.remote_state(),
        &answer("ask-on-pro"),
        false,
    )
    .await;
    assert!(
        matches!(forwarded, Some(DaemonResponse::AgentControlOk { .. })),
        "{forwarded:?}"
    );
    let sent = standby.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["control"]["action"], "team");
    assert!(
        sent[0]["control"]["hostId"].is_null(),
        "the holder's own inbox: {sent:?}"
    );
    assert_eq!(sent[0]["control"]["operation"]["op"], "inboxAnswer");
    assert_eq!(sent[0]["control"]["operation"]["askId"], "ask-on-pro");
}

/// A pane on a machine only the holder paired keeps the holder's URL id: its stop and answer
/// go through the holder under that id, unchanged.
#[tokio::test]
async fn a_third_host_pane_only_the_holder_paired_is_controlled_through_it() {
    let standby = Standby::seeded().await;
    standby
        .respond(&agent_control(
            Some(LINUX_ON_PRO),
            AgentControlOp::Stop {
                session_id: "x:1".into(),
                request_id: None,
            },
        ))
        .await;
    standby
        .respond(&agent_control(Some(LINUX_ON_PRO), answer_op("x:1")))
        .await;
    let sent = standby.sent();
    assert_eq!(sent.len(), 2);
    for body in sent {
        assert_eq!(body["control"]["hostId"], LINUX_ON_PRO);
        assert_eq!(body["control"]["operation"]["sessionId"], "x:1");
    }
}

/// Hand-over names the pane in the holder's names: the holder's pane is `local`, this
/// machine's is its host on the holder, a machine both paired is the holder's id for it.
#[tokio::test]
async fn hand_over_names_the_pane_host_the_way_the_holder_does() {
    let standby = Standby::seeded().await;
    let hand = |host_id: String| DaemonRequest::SupervisorHandOver {
        host_id,
        session_id: "s1".into(),
        instruction: "go".into(),
        supervisor_id: None,
    };
    for host in [pro(), "local".to_owned(), win_on_air()] {
        standby
            .hosts
            .replies
            .lock()
            .push_back(Ok(json!({ "goalId": "g-1" })));
        let answer = standby.respond(&hand(host)).await;
        assert!(
            matches!(answer, Some(DaemonResponse::SupervisorHandOverOk { ref goal_id }) if goal_id == "g-1"),
            "{answer:?}"
        );
    }
    let hosts: Vec<Value> = standby
        .sent()
        .iter()
        .map(|body| body["control"]["hostId"].clone())
        .collect();
    assert_eq!(
        hosts,
        vec![json!("local"), json!(AIR_ON_PRO), json!(WIN_ON_PRO)]
    );
}

/// A holder that has not paired this machine has no name for its panes: the hand-over is
/// refused before anything is sent.
#[tokio::test]
async fn hand_over_of_a_local_pane_the_holder_cannot_name_is_refused_unsent() {
    let standby = Standby::paired();
    let mut reply = holder_snapshot_reply();
    reply["selfHostIdOnHolder"] = Value::Null;
    standby.hosts.replies.lock().push_back(Ok(reply));
    let hand = DaemonRequest::SupervisorHandOver {
        host_id: "local".into(),
        session_id: "s1".into(),
        instruction: "go".into(),
        supervisor_id: None,
    };
    let answer = standby.respond(&hand).await;
    let Some(DaemonResponse::Error { code, details, .. }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(code.as_deref(), Some("REMOTE_HOST_UNMAPPED"));
    assert_eq!(details.expect("details")["status"], 409);
    assert_eq!(
        standby.sent(),
        vec![json!({ "read": { "view": "snapshot" } })],
        "only the snapshot read went out"
    );
}

/// The holder refuses an Air-local pane whose working directory no project of its supervisor
/// checks out (409 `SUPERVISOR_PROJECT_UNKNOWN`, as the peer route answers it): the standby
/// reports that typed code and status, never a generic remote error.
#[tokio::test]
async fn a_holder_hand_over_refusal_keeps_its_code_on_the_standby() {
    let standby = Standby::seeded().await;
    let refused = crate::paired_host::client::map_operation_http_error(
        reqwest::StatusCode::CONFLICT,
        Some(&reqwest::header::HeaderValue::from_static("application/json")),
        None,
        br#"{"error":{"code":"SUPERVISOR_PROJECT_UNKNOWN","message":"no project of this supervisor checks out the working directory","retryable":false,"requestId":"3941b9de-b16d-4d9a-ae0a-118f90fd91f4","details":{}}}"#,
    );
    standby.hosts.replies.lock().push_back(Err(refused));
    let hand = DaemonRequest::SupervisorHandOver {
        host_id: "local".into(),
        session_id: "s1".into(),
        instruction: "go".into(),
        supervisor_id: None,
    };
    let answer = standby.respond(&hand).await;
    let Some(DaemonResponse::Error { code, details, .. }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(code.as_deref(), Some("SUPERVISOR_PROJECT_UNKNOWN"));
    assert_eq!(details.expect("details")["status"], 409);
    assert_eq!(standby.sent().len(), 1, "sent once, never retried");
}

/// Converse mentions go out in the holder's names and the holder's answer comes back in this
/// machine's.
#[tokio::test]
async fn converse_mentions_and_holder_answers_are_translated() {
    let standby = Standby::seeded().await;
    standby.hosts.replies.lock().push_back(Ok(
        json!({ "reply": { "mentions": ["local:p1", format!("{AIR_ON_PRO}:a1")] } }),
    ));
    let converse = DaemonRequest::SupervisorConverseV1 {
        text: "look".into(),
        mentions: vec![format!("{}:p1", pro()), "local:a1".into()],
        request_id: "r2".into(),
        question_id: Some("q1".into()),
        supervisor_id: None,
    };
    let answer = standby.respond(&converse).await;
    let Some(DaemonResponse::SupervisorConverseV1Ok { value }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(
        standby.sent()[0]["converse"]["mentions"],
        json!(["local:p1", format!("{AIR_ON_PRO}:a1")])
    );
    assert_eq!(standby.sent()[0]["converse"]["questionId"], "q1");
    assert_eq!(
        value["reply"]["mentions"],
        json!([format!("{}:p1", pro()), "local:a1"])
    );
}

/// A converse forwarded to the holder is a reply wait, not in-flight work: while this standby's
/// handover gate is closed it answers the typed retryable code at once (it never holds the
/// drain), and once the gate reopens the same request id is forwarded and answered.
#[tokio::test]
async fn the_handover_gate_ends_a_forwarded_converse_wait_and_the_same_id_goes_through_after() {
    let standby = Standby::seeded().await;
    let server = DaemonServer::new();
    let converse = DaemonRequest::SupervisorConverseV1 {
        text: "look".into(),
        mentions: Vec::new(),
        request_id: "r-handover".into(),
        question_id: None,
        supervisor_id: None,
    };
    crate::hub_runtime::release_reply_waits(server.remote_state(), true);
    let ended =
        holder_response_via(&standby.route(), server.remote_state(), &converse, false).await;
    let Some(DaemonResponse::Error { code, details, .. }) = ended else {
        panic!("{ended:?}")
    };
    assert_eq!(
        code.as_deref(),
        Some(ferryx_hub::supervisor::transcript::REPLY_HANDED_OVER)
    );
    assert_eq!(details.expect("details")["status"], 503, "retryable");
    assert!(standby.sent().is_empty(), "nothing reached the holder");

    crate::hub_runtime::release_reply_waits(server.remote_state(), false);
    standby
        .hosts
        .replies
        .lock()
        .push_back(Ok(json!({ "reply": { "text": "done" } })));
    let answer =
        holder_response_via(&standby.route(), server.remote_state(), &converse, false).await;
    let Some(DaemonResponse::SupervisorConverseV1Ok { value }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(value["reply"]["text"], "done");
    let sent = standby.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["converse"]["requestId"], "r-handover");
}

/// The desktop snapshot on a standby: lease fields stay local, the supervisor state is the
/// holder's, and a later failed read keeps the last view with the reason.
#[tokio::test]
async fn the_standby_snapshot_shows_the_holder_view_and_keeps_it_when_the_holder_goes_away() {
    let standby = Standby::paired();
    let local = json!({ "hub": { "role": "standby", "holderPairing": "paired" }, "lanes": [], "watched": [], "actions": [], "supervisor": null });
    standby
        .hosts
        .replies
        .lock()
        .push_back(Ok(holder_snapshot_reply()));
    let shown = holder_snapshot(&standby.route(), local.clone()).await;
    assert_eq!(
        shown["hub"]["role"], "standby",
        "this daemon's lease fields stay"
    );
    assert_eq!(shown["lanes"], json!([{ "laneKey": "l1" }]));
    assert_eq!(shown["supervisor"], json!({ "goals": 1 }));
    assert_eq!(shown["watched"][1]["sessionRef"], "local:a1");
    assert_eq!(shown["hub"]["selfHostIdOnHolder"], AIR_ON_PRO);
    assert!(shown["hub"]["holderView"]["error"].is_null());
    let reached = shown["hub"]["holderView"]["reachedAtMs"]
        .as_i64()
        .expect("reached");

    standby
        .hosts
        .replies
        .lock()
        .push_back(Err(ClientError::local("TIMEOUT")));
    let stale = holder_snapshot(&standby.route(), local).await;
    assert_eq!(
        stale["hub"]["holderView"]["error"]["code"],
        "SUPERVISOR_UNAVAILABLE"
    );
    assert_eq!(
        stale["hub"]["holderView"]["reachedAtMs"], reached,
        "the last view, not a blank panel"
    );
    assert_eq!(stale["lanes"], json!([{ "laneKey": "l1" }]));
}

/// A standby not paired to the holder still answers SUPERVISOR_STANDBY naming it, sends
/// nothing, and its snapshot says why.
#[tokio::test]
async fn an_unpaired_standby_still_answers_supervisor_standby() {
    let standby = Standby {
        account: FakeAccount {
            session: false,
            grants: parking_lot::Mutex::new(Vec::new()),
        },
        ..Standby::paired()
    };
    standby.hosts.hosts.lock().clear();
    let answer = standby
        .respond(&DaemonRequest::SupervisorGlobalPause {
            paused: true,
            supervisor_id: None,
        })
        .await;
    let Some(DaemonResponse::Error { code, details, .. }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(
        code.as_deref(),
        Some(ferryx_hub::holder::SUPERVISOR_STANDBY)
    );
    assert_eq!(details.expect("details")["holderMachineId"], "mach-b");
    let shown = holder_snapshot(&standby.route(), json!({ "hub": {} })).await;
    assert_eq!(
        shown["hub"]["holderView"]["error"]["code"],
        ferryx_hub::holder::SUPERVISOR_STANDBY
    );
    assert!(shown["hub"]["holderView"]["reachedAtMs"].is_null());
    assert!(standby.sent().is_empty());
}

/// A holder whose release lacks the peer routes is reported outdated, on the first read as
/// on a control, after one attempt each.
#[tokio::test]
async fn an_outdated_holder_is_reported_as_such() {
    let standby = Standby::paired();
    standby
        .hosts
        .replies
        .lock()
        .push_back(Err(ClientError::local(
            "PAIRED_HOST_CAPABILITY_UNAVAILABLE",
        )));
    let answer = standby
        .respond(&DaemonRequest::SupervisorGlobalPause {
            paused: true,
            supervisor_id: None,
        })
        .await;
    let Some(DaemonResponse::Error { code, .. }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(
        code.as_deref(),
        Some(ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED)
    );
    assert_eq!(
        standby.sent().len(),
        1,
        "the names read only; the pause never went out"
    );

    let seeded = Standby::seeded().await;
    let untyped = crate::paired_host::client::map_operation_http_error(
        reqwest::StatusCode::NOT_FOUND,
        None,
        None,
        b"",
    );
    seeded.hosts.replies.lock().push_back(Err(untyped));
    let answer = seeded
        .respond(&DaemonRequest::SupervisorSettings {
            enabled: None,
            supervisor_id: None,
        })
        .await;
    let Some(DaemonResponse::Error { code, .. }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(
        code.as_deref(),
        Some(ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED)
    );
    assert_eq!(seeded.sent().len(), 1);
}

/// An older holder without the peer routes: a pane read (list, read, wait, events) falls back to
/// the paired agent-control path; a pane mutation is reported outdated and not sent again.
#[tokio::test]
async fn pane_reads_to_an_outdated_holder_take_the_agent_control_path() {
    let standby = Standby::seeded().await;
    let reads = [
        AgentControlOp::List,
        AgentControlOp::Read {
            session_id: "s9".into(),
        },
        AgentControlOp::Wait {
            session_id: "s9".into(),
            until: "idle".into(),
            instance: None,
            after_revision: None,
            after: 0,
            timeout_ms: 10,
        },
        AgentControlOp::Events {
            instance: None,
            after: 0,
        },
    ];
    for op in reads {
        standby.hosts.sent.lock().clear();
        standby
            .hosts
            .replies
            .lock()
            .push_back(Err(ClientError::local(
                "PAIRED_HOST_CAPABILITY_UNAVAILABLE",
            )));
        let answer = standby
            .respond(&agent_control(Some(&pro()), op.clone()))
            .await;
        assert!(answer.is_none(), "{op:?}: {answer:?}");
        assert_eq!(standby.sent().len(), 1, "{op:?}: one attempt");
    }
    standby.hosts.sent.lock().clear();
    standby
        .hosts
        .replies
        .lock()
        .push_back(Err(ClientError::local(
            "PAIRED_HOST_CAPABILITY_UNAVAILABLE",
        )));
    let send = AgentControlOp::Send {
        expected_conversation_id: None,
        session_id: "s9".into(),
        text: "go".into(),
        request_id: Some("t1".into()),
        receipt: false,
    };
    let answer = standby.respond(&agent_control(Some(&pro()), send)).await;
    let Some(DaemonResponse::Error { code, .. }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(
        code.as_deref(),
        Some(ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED)
    );
    assert_eq!(standby.sent().len(), 1);
}

/// The holder moves while a pause is in flight: the old holder, now a standby, refuses it,
/// the refusal is reported once and the pause is not sent again anywhere; the names read from
/// the old holder are not used for the new one.
#[tokio::test]
async fn a_holder_change_mid_flight_applies_nothing_twice() {
    let standby = Standby::seeded().await;
    let moved = crate::paired_host::client::map_operation_http_error(
        reqwest::StatusCode::CONFLICT,
        Some(&reqwest::header::HeaderValue::from_static("application/json")),
        None,
        br#"{"error":{"code":"SUPERVISOR_STANDBY","message":"standby","retryable":false,"requestId":"3941b9de-b16d-4d9a-ae0a-118f90fd91f4","details":{"holderMachineId":"mach-c","holderLabel":"Laptop C"}}}"#,
    );
    standby.hosts.replies.lock().push_back(Err(moved));
    let answer = standby
        .respond(&DaemonRequest::SupervisorGlobalPause {
            paused: true,
            supervisor_id: None,
        })
        .await;
    let Some(DaemonResponse::Error { code, details, .. }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(
        code.as_deref(),
        Some(ferryx_hub::holder::SUPERVISOR_STANDBY)
    );
    assert_eq!(
        details.expect("details")["holderMachineId"],
        "mach-c",
        "the new holder is named"
    );
    assert_eq!(standby.sent().len(), 1, "sent once, never retried");

    let new_holder = Holder {
        machine_id: Some("mach-c".into()),
        label: Some("Laptop C".into()),
    };
    assert!(standby.link.seen_from(&standby.holder).is_some());
    standby.link.note_holder(Some(&new_holder));
    assert!(
        standby.link.seen_from(&new_holder).is_none(),
        "the old holder's names are not the new one's"
    );
    assert!(
        standby.link.seen_from(&standby.holder).is_none(),
        "and are dropped"
    );
}

/// The holder's names need this machine's inventory: unreadable, the snapshot read fails
/// INVENTORY_INCOMPLETE and nothing is cached for later calls.
#[tokio::test]
async fn an_unreadable_inventory_fails_the_holder_view_instead_of_caching_broken_names() {
    let standby = Standby::paired();
    *standby.hosts.list_after_send.lock() = Some(Err("relay unreachable".into()));
    standby
        .hosts
        .replies
        .lock()
        .push_back(Ok(holder_snapshot_reply()));
    let answer = standby
        .respond(&DaemonRequest::SupervisorReadV1 {
            request: SupervisorReadAction::Snapshot,
            supervisor_id: None,
        })
        .await;
    let Some(DaemonResponse::Error { code, .. }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(code.as_deref(), Some("INVENTORY_INCOMPLETE"));
    assert!(
        standby.link.seen_from(&standby.holder).is_none(),
        "no names cached"
    );
}

/// A holder gone from the inventory between its answer and the names is refused like an
/// unpaired holder, naming it, and nothing is cached.
#[tokio::test]
async fn a_holder_missing_from_the_inventory_is_refused_not_named_empty() {
    let standby = Standby::paired();
    *standby.hosts.list_after_send.lock() = Some(Ok(vec![paired_host("mach-win")]));
    standby
        .hosts
        .replies
        .lock()
        .push_back(Ok(holder_snapshot_reply()));
    let answer = standby
        .respond(&DaemonRequest::SupervisorReadV1 {
            request: SupervisorReadAction::Snapshot,
            supervisor_id: None,
        })
        .await;
    let Some(DaemonResponse::Error { code, details, .. }) = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(
        code.as_deref(),
        Some(ferryx_hub::holder::SUPERVISOR_STANDBY)
    );
    assert_eq!(details.expect("details")["holderMachineId"], "mach-b");
    assert!(
        standby.link.seen_from(&standby.holder).is_none(),
        "no names cached"
    );
}

/// A holder answer without the field the desktop reply carries is INTERNAL, never a default.
#[tokio::test]
async fn an_undecodable_holder_answer_is_internal_not_a_default() {
    let standby = Standby::seeded().await;
    standby
        .hosts
        .replies
        .lock()
        .push_back(Ok(json!({ "ok": true })));
    let pause = standby
        .respond(&DaemonRequest::SupervisorSetPaused {
            lane_key: "l1".into(),
            paused: true,
            supervisor_id: None,
        })
        .await;
    assert!(
        matches!(pause, Some(DaemonResponse::Error { ref code, .. }) if code.as_deref() == Some("INTERNAL")),
        "{pause:?}"
    );
    standby
        .hosts
        .replies
        .lock()
        .push_back(Ok(json!({ "ok": true })));
    let hand = DaemonRequest::SupervisorHandOver {
        host_id: pro(),
        session_id: "s1".into(),
        instruction: "go".into(),
        supervisor_id: None,
    };
    let answer = standby.respond(&hand).await;
    assert!(
        matches!(answer, Some(DaemonResponse::Error { ref code, .. }) if code.as_deref() == Some("INTERNAL")),
        "{answer:?}"
    );
}
