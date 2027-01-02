use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::supervisor::pane_host::tests::{launcher, FakeHost, TempDir};

fn spec(request: &str) -> WorkerSpec {
    WorkerSpec {
        request_id: request.to_owned(),
        agent: "maho".to_owned(),
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        role: PaneRole::Worker,
        title: "worker".to_owned(),
        env: BTreeMap::new(),
        vault: false,
        memory: AgentMemory::Off,
        args: Vec::new(),
        model: None,
        effort: None,
        permission: Some(PanePermission::Auto),
        resume: None,
        reuse: None,
        goal_id: None,
    }
}

async fn setup() -> (Arc<PaneLauncher>, Arc<FakeHost>, TempDir) {
    let pool = crate::storage::memory().await.unwrap();
    let dir = TempDir::new("worker-pane");
    let host = Arc::new(FakeHost::default());
    let launcher = Arc::new(launcher(&pool, &dir, Arc::clone(&host)));
    (launcher, host, dir)
}

fn started(start: Start) -> WorkerPane {
    match start {
        Start::Started(pane) => pane,
        Start::Refused(error) => panic!("refused: {error}"),
        Start::Uncertain { why, .. } => panic!("uncertain: {why}"),
    }
}

#[tokio::test]
async fn the_work_is_handed_to_a_new_pane_under_the_run_id() {
    let (launcher, host, _dir) = setup().await;
    let pane = started(start(&launcher, spec("run-1"), "do it").await);
    let state = host.state();
    assert_eq!(state.launches[0].launch_request, launch_request("run-1"));
    assert_eq!(state.launches[0].role, PaneRole::Worker);
    assert_eq!(
        state.handed,
        [(
            pane.session_id().to_owned(),
            "run-1".to_owned(),
            "do it".to_owned()
        )]
    );
}

#[tokio::test]
async fn an_agent_the_host_refuses_is_never_started() {
    let (launcher, host, _dir) = setup().await;
    host.state().refused_agents.insert("maho".to_owned());
    let Start::Refused(error) = start(&launcher, spec("run-1"), "do it").await else {
        panic!("not refused");
    };
    assert!(refused_agent(&error.code), "{error}");
    assert!(host.state().handed.is_empty());
}

#[tokio::test]
async fn a_launch_that_keeps_failing_is_uncertain_and_asked_with_one_request_id() {
    let (launcher, host, _dir) = setup().await;
    host.state().failing_launches = LAUNCH_TRIES as usize;
    let Start::Uncertain { pane, why } = start(&launcher, spec("run-1"), "do it").await else {
        panic!("not uncertain");
    };
    assert!(pane.is_none());
    assert!(why.starts_with(PANE_START_UNCERTAIN), "{why}");
    let state = host.state();
    assert!(state
        .launches
        .iter()
        .all(|launch| launch.launch_request == launch_request("run-1")));
    assert!(state.handed.is_empty());
}

#[tokio::test]
async fn a_handover_that_may_have_been_typed_is_uncertain_and_keeps_the_pane() {
    let (launcher, host, _dir) = setup().await;
    host.state().answers.push_back(Handover::Unknown {
        code: "LOST".to_owned(),
        message: "no answer".to_owned(),
    });
    let Start::Uncertain { pane, .. } = start(&launcher, spec("run-1"), "do it").await else {
        panic!("not uncertain");
    };
    assert!(pane.is_some());
    assert!(host.state().closed.is_empty());
}

#[tokio::test]
async fn a_refused_handover_closes_the_fresh_pane() {
    let (launcher, host, _dir) = setup().await;
    host.state().answers.push_back(Handover::Refused {
        code: "BUSY".to_owned(),
        message: "a draft".to_owned(),
    });
    assert!(matches!(
        start(&launcher, spec("run-1"), "do it").await,
        Start::Refused(_)
    ));
    assert_eq!(host.state().closed.len(), 1);
}

#[tokio::test]
async fn following_ends_with_the_turn_result() {
    let (launcher, host, _dir) = setup().await;
    let mut pane = started(start(&launcher, spec("run-1"), "do it").await);
    let finished = TurnOutcome::Finished {
        text: "done".to_owned(),
        truncated: false,
        usage: Some(7),
    };
    host.state()
        .results
        .insert("run-1".to_owned(), finished.clone());
    assert_eq!(pane.follow(None).await.unwrap(), Ended::Settled(finished));
}

#[tokio::test]
async fn a_pane_that_closes_mid_turn_is_gone() {
    let (launcher, host, _dir) = setup().await;
    let mut pane = started(start(&launcher, spec("run-1"), "do it").await);
    host.state().panes.remove(pane.session_id());
    assert!(matches!(pane.follow(None).await.unwrap(), Ended::Gone(_)));
}

#[tokio::test]
async fn an_agent_that_left_its_pane_is_gone() {
    let (launcher, host, _dir) = setup().await;
    let mut pane = started(start(&launcher, spec("run-1"), "do it").await);
    host.state()
        .panes
        .get_mut(pane.session_id())
        .unwrap()
        .agent_present = Some(false);
    assert!(matches!(pane.follow(None).await.unwrap(), Ended::Gone(_)));
}

#[tokio::test]
async fn a_turn_past_its_deadline_is_interrupted_and_the_pane_stays() {
    let (launcher, host, _dir) = setup().await;
    let mut pane = started(start(&launcher, spec("run-1"), "do it").await);
    let ended = pane.follow(Some(Duration::from_millis(50))).await.unwrap();
    assert_eq!(ended, Ended::TimedOut);
    let state = host.state();
    assert_eq!(
        state.interrupts,
        [(pane.session_id().to_owned(), "run-1:stop".to_owned())]
    );
    assert!(state.closed.is_empty());
}

#[tokio::test]
async fn a_steer_makes_its_request_the_one_that_counts() {
    let (launcher, host, _dir) = setup().await;
    let mut pane = started(start(&launcher, spec("run-1"), "do it").await);
    let (handed, earlier) = pane.steer("run-1:fix-1", "also this").await;
    assert_eq!(handed, Handover::Typed);
    assert_eq!(earlier, None);
    assert_eq!(pane.request(), "run-1:fix-1");

    host.state().answers.push_back(Handover::Queued {
        reason: "busy".to_owned(),
    });
    let (_, earlier) = pane.steer("run-1:fix-2", "and this").await;
    assert_eq!(earlier.as_deref(), Some("run-1:fix-1"));
    assert_eq!(pane.request(), "run-1:fix-2");
}

#[tokio::test]
async fn closing_twice_closes_once() {
    let (launcher, host, _dir) = setup().await;
    let pane = started(start(&launcher, spec("run-1"), "do it").await);
    pane.close().await.unwrap();
    pane.close().await.unwrap();
    pane.stop().await.unwrap();
    assert_eq!(host.state().closed.len(), 1);
    assert!(host.state().interrupts.is_empty());
    assert!(
        host.state().stopped.is_empty(),
        "a finished pane closes as done"
    );
}

/// M1: a worker whose interrupt call fails is still closed as a stop.
#[tokio::test]
async fn a_worker_whose_interrupt_fails_is_still_closed_as_a_stop() {
    let (launcher, host, _dir) = setup().await;
    let pane = started(start(&launcher, spec("run-1"), "do it").await);
    host.state().interrupt_fails = true;
    pane.stop().await.unwrap();
    assert_eq!(host.state().stopped, [pane.session_id().to_owned()]);
}

/// A worker stop is a stop of the pane's work: the close asks the daemon to end what the agent
/// started too, while a finished pane closes as an ordinary close.
#[tokio::test]
async fn a_stopped_worker_closes_its_pane_as_a_stop() {
    let (launcher, host, _dir) = setup().await;
    let pane = started(start(&launcher, spec("run-1"), "do it").await);
    pane.stop().await.unwrap();
    let state = host.state();
    assert_eq!(state.interrupts.len(), 1);
    assert_eq!(state.stopped, [pane.session_id().to_owned()]);
}

#[tokio::test]
async fn the_pane_of_a_previous_attempt_takes_the_next_one() {
    let (launcher, host, _dir) = setup().await;
    let first = started(start(&launcher, spec("run-1"), "do it").await);
    first.keep();
    let mut again = spec("run-2");
    again.reuse = Some((first.session_id().to_owned(), first.guard_id().to_owned()));
    let second = started(start(&launcher, again, "fix it").await);
    assert_eq!(second.session_id(), first.session_id());
    assert_eq!(host.state().launches.len(), 1);
}

/// The pane's agent standing on a dialog of its own, as agent control reads it.
fn on_dialog(question: &str, approval: bool) -> crate::supervisor::pane_host::PaneReading {
    let mut reading = FakeHost::live_reading(None);
    reading.activity = crate::supervisor::pane_host::PaneActivity::Blocked;
    reading.prompt_open = true;
    reading.prompt_id = Some("p-1".to_owned());
    reading.prompt = Some(crate::supervisor::pane_prompt::OpenPrompt {
        id: "p-1".to_owned(),
        screen_revision: "r-1".to_owned(),
        title: None,
        question: question.to_owned(),
        options: vec!["Yes".to_owned(), "No".to_owned()],
        custom: None,
        approval,
    });
    reading
}

/// The agent reads idle between a failed model call and its next try: the run goes on, and only an
/// agent that stays that way ends it as not known.
#[tokio::test]
async fn an_idle_agent_without_an_end_of_its_turn_is_given_time_to_go_on() {
    let (launcher, host, _dir) = setup().await;
    let mut retried = started(start(&launcher, spec("run-1"), "do it").await);
    let mut silent = started(start(&launcher, spec("run-2"), "do it").await);
    let unknown = TurnOutcome::Unknown { reason: None };
    let set = |run: &str, outcome: TurnOutcome| {
        host.state().results.insert(run.to_owned(), outcome);
    };
    set("run-1", unknown.clone());
    set("run-2", unknown.clone());
    tokio::time::pause();
    let mut failures = 0;
    assert_eq!(retried.poll(&mut failures).await, Ok(None));
    set("run-1", TurnOutcome::Stopped);
    assert_eq!(
        retried.follow(None).await,
        Ok(Ended::Settled(TurnOutcome::Stopped))
    );

    let began = tokio::time::Instant::now();
    assert_eq!(silent.follow(None).await, Ok(Ended::Settled(unknown)));
    assert!(began.elapsed() >= NO_END_BOUND);
}

/// D-2: work the pane queued while its agent stands on its own start question ends within the
/// bound with that question, nothing answered and nothing interrupted, instead of waiting for
/// ever.
#[tokio::test]
async fn queued_work_behind_the_agents_own_dialog_ends_within_the_bound() {
    let (launcher, host, _dir) = setup().await;
    host.state().answers.push_back(Handover::Queued {
        reason: "a prompt is open".to_owned(),
    });
    let mut pane = started(start(&launcher, spec("run-1"), "do it").await);
    host.set_reading(
        pane.session_id(),
        Some(on_dialog("Trust project folder?", false)),
    );
    tokio::time::pause();
    let began = tokio::time::Instant::now();
    let Ended::StartDialog(why) = pane.follow(None).await.unwrap() else {
        panic!("the follow did not end on the dialog");
    };
    assert!(began.elapsed() >= START_DIALOG_BOUND);
    assert!(began.elapsed() < START_DIALOG_BOUND + WAIT_SLICE * 2);
    assert!(why.starts_with(PANE_START_DIALOG), "{why}");
    assert!(why.contains("Trust project folder?"), "{why}");
    assert!(why.contains(pane.session_id()), "{why}");
    let state = host.state();
    assert!(state.prompt_answers.is_empty(), "nobody answers the dialog");
    assert!(state.interrupts.is_empty());
    assert!(state.closed.is_empty(), "the pane stays for the owner");
}

/// M2: the agent took the queued work and asked an ordinary question before any reading showed
/// it working. The daemon's queue no longer holds the message, so the question is the turn's own:
/// no start dialog however long it stays open. On the old rule ("never seen working") the follow
/// ended as a start dialog after the bound, a job was stopped mid-turn and a goal held.
#[tokio::test]
async fn a_question_asked_between_two_readings_is_not_a_start_dialog() {
    let (launcher, host, _dir) = setup().await;
    host.state().answers.push_back(Handover::Queued {
        reason: "the agent is starting".to_owned(),
    });
    let mut pane = started(start(&launcher, spec("run-1"), "do it").await);
    host.type_queued("run-1");
    host.set_reading(pane.session_id(), Some(on_dialog("Which repo?", false)));
    tokio::time::pause();
    assert_eq!(
        pane.follow(Some(START_DIALOG_BOUND * 3)).await.unwrap(),
        Ended::TimedOut
    );
    assert_eq!(
        host.state().handed.len(),
        1,
        "asking the queue queues nothing"
    );
}

/// B-B2: the follow reports the agent's own dialog once and may go on. When the owner answers
/// it in the pane, the queue types the work and the same follow settles it: the work is handed
/// once and its result arrives without a resume. On the old code the follow ended for good and a
/// resumed run handed the work a second time.
#[tokio::test]
async fn work_behind_an_answered_start_dialog_runs_once_under_the_same_follow() {
    let (launcher, host, _dir) = setup().await;
    host.state().answers.push_back(Handover::Queued {
        reason: "a prompt is open".to_owned(),
    });
    let mut pane = started(start(&launcher, spec("run-1"), "do it").await);
    host.set_reading(
        pane.session_id(),
        Some(on_dialog("Trust project folder?", false)),
    );
    tokio::time::pause();
    assert!(matches!(
        pane.follow(None).await.unwrap(),
        Ended::StartDialog(_)
    ));
    // The owner answers the dialog: the queue types the work and the agent finishes it.
    host.type_queued("run-1");
    host.set_reading(pane.session_id(), Some(FakeHost::live_reading(None)));
    host.set_result(
        "run-1",
        TurnOutcome::Finished {
            text: "done".to_owned(),
            truncated: false,
            usage: None,
        },
    );
    assert!(matches!(
        pane.follow(None).await.unwrap(),
        Ended::Settled(TurnOutcome::Finished { .. })
    ));
    let state = host.state();
    assert_eq!(state.handed.len(), 1, "the work is handed once");
    assert!(state.closed.is_empty(), "the pane stays");
}

/// M-1: maho's own "Trust project folder?" reads as an approval prompt. While the daemon's queue
/// still holds the work untyped it is a start dialog all the same, reported within the bound. On
/// the old code the approval kind was excluded and the run stayed "running" with nobody told.
#[tokio::test]
async fn an_approval_kind_dialog_in_front_of_queued_work_is_a_start_dialog() {
    let (launcher, host, _dir) = setup().await;
    host.state().answers.push_back(Handover::Queued {
        reason: "a prompt is open".to_owned(),
    });
    let mut pane = started(start(&launcher, spec("run-1"), "do it").await);
    host.set_reading(
        pane.session_id(),
        Some(on_dialog("Trust project folder?", true)),
    );
    tokio::time::pause();
    let began = tokio::time::Instant::now();
    let ended = pane.follow(None).await.unwrap();
    let Ended::StartDialog(why) = ended else {
        panic!("the follow did not end on the dialog: {ended:?}");
    };
    assert!(began.elapsed() < START_DIALOG_BOUND + WAIT_SLICE * 2);
    assert!(why.contains("Trust project folder?"), "{why}");
    assert!(host.state().prompt_answers.is_empty());
}

/// A prompt in a turn the agent took (typed work, or queued work the agent was seen working on)
/// is the turn's own, whatever its kind: it never counts as a start dialog.
#[tokio::test]
async fn a_prompt_in_a_turn_the_agent_took_is_not_a_start_dialog() {
    let (launcher, host, _dir) = setup().await;
    let mut typed = started(start(&launcher, spec("run-1"), "do it").await);
    host.set_reading(typed.session_id(), Some(on_dialog("Pick one", false)));

    host.state().answers.push_back(Handover::Queued {
        reason: "busy".to_owned(),
    });
    let mut worked = started(start(&launcher, spec("run-2"), "do it").await);
    let mut working = FakeHost::live_reading(None);
    working.activity = crate::supervisor::pane_host::PaneActivity::Working;
    host.set_reading(worked.session_id(), Some(working));

    host.state().answers.push_back(Handover::Queued {
        reason: "busy".to_owned(),
    });
    let mut approving = started(start(&launcher, spec("run-3"), "do it").await);
    host.type_queued("run-3");
    host.set_reading(approving.session_id(), Some(on_dialog("Run rm?", true)));

    tokio::time::pause();
    let deadline = START_DIALOG_BOUND * 3;
    let mut failures = 0;
    assert_eq!(worked.poll(&mut failures).await.unwrap(), None);
    host.set_reading(worked.session_id(), Some(on_dialog("Pick one", false)));
    for pane in [&mut typed, &mut worked, &mut approving] {
        assert_eq!(pane.follow(Some(deadline)).await.unwrap(), Ended::TimedOut);
    }
}
