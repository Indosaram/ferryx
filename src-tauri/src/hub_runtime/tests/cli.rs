use super::*;

/// `ferryx-cli mcp` runs beside the daemon, whose pool may hold the database: its open
/// never swaps a staged import in.
#[tokio::test]
async fn the_mcp_open_leaves_a_staged_import_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("hub.sqlite");
    ferryx_hub::storage::connect(&live)
        .await
        .unwrap()
        .close()
        .await;
    let incoming = dir.path().join(ferryx_hub::checkpoint_import::INCOMING_DB);
    std::fs::write(&incoming, b"staged import").unwrap();
    let pool = open_mcp_pool(&live).await.unwrap();
    pool.close().await;
    assert_eq!(
        std::fs::read(&incoming).unwrap(),
        b"staged import",
        "still staged"
    );
    let swapped = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_string_lossy().contains(".pre-move-"));
    assert!(!swapped, "the live database was not moved aside");
}

#[test]
fn only_an_accepted_worker_report_tells_the_views_to_read_again() {
    let daemon = crate::daemon::server::DaemonServer::new_with_paths(None, None);
    let state = daemon.remote_state();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
    let sink = Arc::clone(&seen);
    state.set_desktop_event_sink(Arc::new(move |event, payload| {
        sink.lock().unwrap().push((event.to_owned(), payload));
    }));

    let refused = json!({"ok": false, "code": "NOT_FOUND", "message": "not bound"});
    assert!(!announce_worker_report(state, &refused));
    assert!(!announce_worker_report(state, &json!({"laneKey": "x"})));
    assert!(
        seen.lock().unwrap().is_empty(),
        "a refused report announces nothing"
    );

    let accepted = json!({"ok": true, "wakeEventId": "lane_event:3", "duplicate": false});
    assert!(announce_worker_report(state, &accepted));
    let events = seen.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].0,
        crate::remote::server::agent_control_service::SUPERVISOR_CHANGED_EVENT
    );
    assert_eq!(events[0].1["supervisorReport"], true);
}

#[test]
fn each_hub_pane_launch_gets_its_own_spawn_request_id() {
    let first = hub_spawn_request_id();
    let second = hub_spawn_request_id();
    assert_ne!(
        first, second,
        "a reused id replays the earlier spawn's pane"
    );
    let prefix = format!("hub-{}-", std::process::id());
    assert!(
        first.starts_with(&prefix) && second.starts_with(&prefix),
        "{first} {second}"
    );
}

#[test]
fn run_now_parses_its_flags() {
    let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        RunNow::parse(&args(&["nightly", "--json", "--started-by", "verifier:g1"])),
        Some(RunNow {
            job: "nightly".into(),
            json: true,
            started_by: "verifier:g1".into()
        })
    );
    let plain = RunNow::parse(&args(&["nightly"])).unwrap();
    assert_eq!(plain.started_by, "run-now");
    assert!(!plain.json);
    let line: Value = serde_json::from_str(plain.line().trim()).unwrap();
    assert_eq!(line, json!({"id": "nightly", "startedBy": "run-now"}));
    for bad in [
        &[][..],
        &["--json"][..],
        &["a", "b"][..],
        &["a", "--started-by"][..],
        &["a", "--force"][..],
    ] {
        assert_eq!(RunNow::parse(&args(bad)), None, "{bad:?}");
    }
    assert_eq!(hub_cron_cli(&args(&["run-now"])), 2);
}

#[test]
fn run_now_exits_zero_only_for_a_successful_receipt() {
    let request = RunNow {
        job: "nightly".into(),
        json: true,
        started_by: "run-now".into(),
    };
    let receipt = |status: &str, error: Option<&str>, delivery: Option<&str>| {
        json!({"job_id": "nightly", "run_id": "r1", "status": status, "output": "ok",
               "last_delivery_error": delivery, "error": error})
        .to_string()
    };
    assert_eq!(
        report_run_now(&request, &receipt("succeeded", None, None)),
        0
    );
    assert_eq!(
        report_run_now(&request, &receipt("failed", Some("boom"), None)),
        1
    );
    assert_eq!(
        report_run_now(&request, &receipt("succeeded", None, Some("slack down"))),
        1
    );
    assert_eq!(report_run_now(&request, "not json"), 1);
}

#[cfg(unix)]
#[test]
fn run_now_over_the_socket_exits_by_the_receipt() {
    let request = RunNow {
        job: "nightly".into(),
        json: true,
        started_by: "verifier:g1".into(),
    };
    let (_dir, socket, served) = stub_run_now_socket(
        r#"{"job_id":"nightly","run_id":"r1","status":"succeeded","output":"ok","last_delivery_error":null,"error":null}"#,
    );
    let receipt = run_now_over_socket(&socket, &request).unwrap();
    assert_eq!(report_run_now(&request, &receipt), 0);
    let sent: Value = serde_json::from_str(served.join().unwrap().trim()).unwrap();
    assert_eq!(sent, json!({"id": "nightly", "startedBy": "verifier:g1"}));
    let (_dir, socket, served) = stub_run_now_socket(
        r#"{"job_id":"nightly","run_id":"r2","status":"failed","output":null,"last_delivery_error":null,"error":"exit 3"}"#,
    );
    let receipt = run_now_over_socket(&socket, &request).unwrap();
    assert_eq!(report_run_now(&request, &receipt), 1);
    served.join().unwrap();
}

/// Without the unix socket the CLI runs the job in-process (its recorded caller is tested
/// in `ferryx_hub::schedule`); a missing database is a failure, never a silent success.
#[cfg(not(unix))]
#[test]
fn run_now_without_a_socket_needs_the_hub_database() {
    let dir = tempfile::tempdir().unwrap();
    let request = RunNow {
        job: "nightly".into(),
        json: true,
        started_by: "verifier:g1".into(),
    };
    assert!(run_now_in_process(&dir.path().join("missing.sqlite"), &request).is_err());
}

#[test]
fn approve_rerun_needs_a_numeric_problem_id() {
    assert_eq!(hub_cron_cli(&["approve-rerun".into(), "abc".into()]), 2);
    assert_eq!(hub_cron_cli(&["approve-rerun".into()]), 2);
}

#[test]
fn goal_refusals_map_to_the_cli_exit_codes() {
    use crate::agent_control::{exit_code_for, EXIT_INVALID, EXIT_NOT_FOUND, EXIT_REFUSED};
    use ferryx_hub::goals::GoalError;
    let conflict = SupervisorGoalError::from(GoalError::TurnInFlight("ledger".into()));
    assert_eq!(conflict.code(), "REQUEST_CONFLICT");
    assert_eq!(exit_code_for(conflict.code()), EXIT_REFUSED);
    let missing = SupervisorGoalError::from(GoalError::NoContract("ledger".into()));
    assert_eq!(exit_code_for(missing.code()), EXIT_NOT_FOUND);
    let invalid = SupervisorGoalError::from(GoalError::EmptyContract);
    assert_eq!(exit_code_for(invalid.code()), EXIT_INVALID);
    let decided = revision_refusal(GoalError::InvalidContract(
        "revision 3 is already accepted".into(),
    ));
    assert_eq!(decided.code(), "REQUEST_CONFLICT");
    assert_eq!(
        SupervisorGoalError::Unavailable.code(),
        "SUPERVISOR_UNAVAILABLE"
    );
}

/// The desktop goal actions reach the SUPERVISOR_OWNED fence: on a supervisor goal's lane a
/// change is refused before anything is written, and show still answers.
#[tokio::test]
async fn a_desktop_goal_action_on_a_supervisor_lane_is_refused() {
    use crate::daemon::protocol::SupervisorGoalAction as Action;
    use ferryx_hub::goals::contract::{contract_of, RequirementSpec};
    use ferryx_hub::goals::GoalMode;
    use ferryx_hub::supervisor::{
        self as sv, AdmitRequest, ChannelProvider, ExecutionKind, ExecutionTarget,
    };
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let owner = "slack:T1:U-owner";
    let (identity, project, _) = sv::provision_owner(
        &pool,
        owner,
        "ferryx",
        "github.com/example/ferryx",
        "host-a",
        "/repo/.git",
    )
    .await
    .unwrap();
    let request = AdmitRequest {
        supervisor_id: identity.supervisor_id,
        owner_principal: owner.into(),
        source_adapter: ChannelProvider::Desktop,
        source_message_id: "d-1".into(),
        body: "Create result.txt containing READY.".into(),
        project_id: project.project_id,
        channel_binding_id: None,
        target: ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: "host-a".into(),
        },
        title: "Write result.txt".into(),
        cwd: "/repo".into(),
        instruction: "Create result.txt containing READY.".into(),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "test -f result.txt".into(),
        }],
        mode: GoalMode::Full,
        turn_limit: 5,
        operation_grant: sv::admission::OperationClass::BASELINE.to_vec(),
    };
    let lane = sv::admit_request(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::new(),
        &request,
    )
    .await
    .unwrap()
    .receipt
    .lane_key;

    let refused = apply_goal_action(
        &pool,
        Action::Mode {
            lane_key: lane.clone(),
            mode: GoalMode::Off,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&refused, SupervisorGoalError::Conflict(message) if message.starts_with("SUPERVISOR_OWNED")),
        "{refused}"
    );
    assert_eq!(
        contract_of(&pool, &lane).await.unwrap().unwrap().mode,
        GoalMode::Full
    );
    let (shown, _) = apply_goal_action(
        &pool,
        Action::Show {
            lane_key: lane.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(shown, lane);
    // A revision reaches the fence through its lane: proposed with the owner's words (the
    // lane title), it is neither accepted nor rejected through the legacy path.
    use ferryx_hub::goals::revision::{self, RevisionChange};
    let proposed = revision::propose(
        &pool,
        &lane,
        &RevisionChange::Waive {
            req_id: "r1".into(),
        },
        "Write result.txt",
    )
    .await
    .unwrap();
    let base = contract_of(&pool, &lane).await.unwrap().unwrap().revision;
    for action in [
        Action::AcceptRevision { id: proposed.id },
        Action::RejectRevision { id: proposed.id },
    ] {
        let refused = apply_goal_action(&pool, action).await.unwrap_err();
        assert!(
            matches!(&refused, SupervisorGoalError::Conflict(message) if message.starts_with("SUPERVISOR_OWNED")),
            "{refused}"
        );
    }
    assert_eq!(revision::list_pending(&pool, &lane).await.unwrap().len(), 1);
    assert_eq!(
        contract_of(&pool, &lane).await.unwrap().unwrap().revision,
        base
    );
}

/// Approving a legacy proposal is a typed historical refusal: the lane is not the
/// supervisor's, so it passes the fence, and nothing is sent or changed.
#[tokio::test]
async fn approving_a_legacy_proposal_is_refused_as_history() {
    use crate::daemon::protocol::SupervisorGoalAction as Action;
    use ferryx_hub::goals::contract::{contract_of, set_contract, RequirementSpec};
    use ferryx_hub::goals::GoalMode;
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::lanes::state::insert_lane(
        &pool,
        "ledger",
        "Ledger",
        "lead",
        "/repo",
        "file marker",
    )
    .await
    .unwrap();
    let requirement = RequirementSpec {
        id: "r1".into(),
        text: "reconcile runs".into(),
        verifier: "cargo test reconcile".into(),
    };
    set_contract(&pool, "ledger", &[requirement], GoalMode::Supervised, 5)
        .await
        .unwrap();
    let before = contract_of(&pool, "ledger").await.unwrap().unwrap();
    let refused = apply_goal_action(
        &pool,
        Action::Approve {
            lane_key: "ledger".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&refused, SupervisorGoalError::LegacyLaneHistorical(_)),
        "{refused}"
    );
    assert_eq!(
        refused.code(),
        ferryx_hub::lanes::runner::LEGACY_LANE_HISTORICAL
    );
    assert_eq!(contract_of(&pool, "ledger").await.unwrap().unwrap(), before);
}

/// `supervisor submit` binds the chosen pane at admission and `dispatch status` reads it
/// back with its dispatch; a second goal on the same pane is refused SESSION_ALREADY_BOUND,
/// and reading the status writes nothing.
#[tokio::test]
async fn dispatch_submit_binds_the_pane_and_status_reads_without_writing() {
    use crate::daemon::protocol::SupervisorDispatchAction as Action;
    use ferryx_hub::supervisor as sv;
    let pool = ferryx_hub::storage::memory().await.unwrap();
    sv::provision_owner(
        &pool,
        "qa-owner",
        "qa",
        "qa:qa",
        "paired-1",
        "/work/qa/.git",
    )
    .await
    .unwrap();
    let work: sv::admission::SubmitWork = serde_json::from_value(json!({
        "title": "Write result.txt",
        "instruction": "Create result.txt containing READY.",
        "requirements": [{"id": "r1", "text": "result.txt contains READY", "verifier": "test -f result.txt"}],
        "operations": ["edit"],
    }))
    .unwrap();
    let submit = |message_id: &str| Action::Submit {
        message_id: message_id.into(),
        body: "Create result.txt containing READY.".into(),
        host_id: Some("paired-1".into()),
        session_id: Some("pane-1".into()),
        work: Box::new(work.clone()),
    };
    let admitted = apply_dispatch_action(&pool, submit("m-1")).await.unwrap();
    assert_eq!(admitted["outcome"], "admitted", "{admitted}");
    let goal_id = admitted["receipt"]["goal_id"].as_str().unwrap().to_owned();
    let refused = apply_dispatch_action(&pool, submit("m-2"))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), sv::SESSION_ALREADY_BOUND, "{refused}");

    // Every row the status reads, in full (revision and timestamps included).
    let fingerprint = || async {
        (
            sv::goal_of(&pool, &goal_id).await.unwrap(),
            sv::execution_binding_of(&pool, &goal_id).await.unwrap(),
            sv::dispatches_of(&pool, &goal_id).await.unwrap(),
        )
    };
    let before = fingerprint().await;
    let status = apply_dispatch_action(
        &pool,
        Action::Status {
            goal_id: goal_id.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(fingerprint().await, before, "a status read writes nothing");
    assert_eq!(status["goal"]["runState"], "ready", "{status}");
    assert_eq!(status["goal"]["revision"], 1);
    assert_eq!(status["binding"]["hostId"], "paired-1");
    assert_eq!(status["binding"]["providerSessionId"], "pane-1");
    let dispatches = status["dispatches"].as_array().unwrap();
    assert_eq!(dispatches.len(), 1);
    assert_eq!(
        dispatches[0]["requestId"],
        admitted["receipt"]["dispatch_request_id"]
    );
    assert_eq!(dispatches[0]["state"], "ready");
    assert!(dispatches[0]["acceptedAt"].is_null() && dispatches[0]["uncertainCode"].is_null());

    let missing = apply_dispatch_action(
        &pool,
        Action::Status {
            goal_id: "00000000-0000-4000-8000-000000000000".into(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(missing.code(), "NOT_FOUND");
}

#[test]
fn a_failed_control_reply_exits_nonzero() {
    assert_eq!(
        control_exit_code("{\"status\":\"ok\",\"op\":\"start\"}\n", false),
        0
    );
    assert_eq!(
        control_exit_code(
            "{\"status\":\"failed\",\"error\":\"hub start was not persisted\"}\n",
            false
        ),
        1
    );
    assert_eq!(
        control_exit_code("{\"status\":\"ok\",\"healthy\":false}", false),
        0
    );
    assert_eq!(
        control_exit_code("{\"status\":\"ok\",\"healthy\":false}", true),
        1
    );
    assert_eq!(
        control_exit_code("{\"status\":\"ok\",\"healthy\":true}", true),
        0
    );
}
