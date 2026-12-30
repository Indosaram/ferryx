use super::*;
use crate::supervisor::pane_host::tests::FakeHost;
use crate::supervisor::pane_host::{Handover, AGENT_UNSUPPORTED};
use crate::supervisor::pane_session::tests::{rig, Rig, MEMBER, OWNER};
use crate::supervisor::pane_session::SessionState;
use crate::supervisor::session_tools::FleetSource;
use crate::supervisor::ChannelProvider;

mod hold_table;
mod later;
mod parity;
mod prompt_answer;

fn route_of(rig: &Rig) -> Messages {
    Messages::new(
        rig.pool.clone(),
        Arc::clone(&rig.sessions),
        None,
        SessionDefaults {
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            choice: SessionChoice::agent(super::super::pane_session::DEFAULT_AGENT),
        },
    )
}

fn app(place: Place) -> Origin {
    Origin {
        surface: ChannelProvider::DESKTOP,
        place,
        reply: Reply::App {
            client: "client-1".to_owned(),
        },
    }
}

fn from(sender: SenderIn, request_id: &str, text: &str, origin: Origin) -> Submission {
    Submission {
        request_id: request_id.to_owned(),
        sender,
        origin,
        text: text.to_owned(),
        session: None,
        cwd: None,
        title: None,
    }
}

fn owner_says(request_id: &str, text: &str) -> Submission {
    from(
        SenderIn::Person(OWNER.to_owned()),
        request_id,
        text,
        app(Place::Private),
    )
}

fn event(request_id: &str, goal: Option<&str>, text: &str) -> Submission {
    from(
        SenderIn::Internal {
            source: "lane".to_owned(),
            goal: goal.map(str::to_owned),
        },
        request_id,
        text,
        Origin {
            surface: ChannelProvider::SYSTEM,
            place: Place::Private,
            reply: Reply::Silent,
        },
    )
}

async fn state_of(route: &Messages, request_id: &str) -> MessageState {
    route.message(request_id).await.unwrap().unwrap().state
}

fn handed_ids(host: &FakeHost) -> Vec<String> {
    host.state()
        .handed
        .iter()
        .map(|(_, request_id, _)| request_id.clone())
        .collect()
}

/// Settles `request_id` in the fake daemon and lets the route take it in: the result task
/// wakes the route once it read the result, and the next step settles the message.
async fn settle(route: &Messages, host: &FakeHost, request_id: &str, outcome: TurnOutcome) {
    // The step the running route takes on its own (also after a restart) awaits the result.
    route.tick().await.unwrap();
    host.set_result(request_id, outcome);
    // A wake stored by an earlier submit is no result: wait for the result task's own report.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !route.outcomes.lock().unwrap().contains_key(request_id) {
            route.wake.notified().await;
        }
    })
    .await
    .expect("the result task wakes the route");
    route.tick().await.unwrap();
}

fn finished(text: &str) -> TurnOutcome {
    TurnOutcome::Finished {
        text: text.to_owned(),
        truncated: false,
        usage: None,
    }
}

#[tokio::test]
async fn the_same_request_id_answers_the_stored_message_and_other_text_is_refused() {
    let rig = rig(true).await;
    let route = route_of(&rig);

    let first = route.submit(owner_says("r1", "hello")).await.unwrap();
    let again = route.submit(owner_says("r1", "hello")).await.unwrap();
    let other = route.submit(owner_says("r1", "something else")).await;

    assert!(!first.repeated);
    assert!(again.repeated);
    assert_eq!(first.session, again.session);
    assert_eq!(other.unwrap_err().code, MESSAGE_CONFLICT);
}

#[tokio::test]
async fn an_owner_message_is_handed_over_before_an_earlier_internal_one() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(event("e1", None, "worker finished"))
        .await
        .unwrap();
    route.submit(owner_says("o1", "status?")).await.unwrap();

    route.tick().await.unwrap();

    assert_eq!(handed_ids(&rig.host), vec!["o1".to_owned()]);
    assert_eq!(state_of(&route, "e1").await, MessageState::Accepted);
}

#[tokio::test]
async fn internal_messages_of_one_goal_are_handed_over_together() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(event("e1", Some("goal-1"), "worker A finished"))
        .await
        .unwrap();
    route
        .submit(event("e2", Some("goal-1"), "worker B finished"))
        .await
        .unwrap();

    route.tick().await.unwrap();

    let handed = rig.host.state().handed.clone();
    assert_eq!(handed.len(), 1, "one hand-over for the goal");
    assert!(handed[0].2.contains("worker A finished"));
    assert!(handed[0].2.contains("worker B finished"));
    let second = route.message("e2").await.unwrap().unwrap();
    assert_eq!(second.joined.as_deref(), Some("e1"));
}

#[tokio::test]
async fn an_internal_message_never_interrupts_a_running_turn() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);

    route
        .submit(event("e1", None, "worker finished"))
        .await
        .unwrap();
    route.tick().await.unwrap();

    assert_eq!(handed_ids(&rig.host), vec!["o1".to_owned()]);
    assert!(rig.host.state().steered.is_empty());
    assert_eq!(state_of(&route, "e1").await, MessageState::Accepted);

    settle(&route, &rig.host, "o1", finished("done")).await;
    assert_eq!(state_of(&route, "o1").await, MessageState::Finished);
    assert_eq!(
        handed_ids(&rig.host),
        vec!["o1".to_owned(), "e1".to_owned()]
    );
}

#[tokio::test]
async fn a_settled_app_message_is_delivered_once_with_its_reply() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let mut events = route.subscribe();
    route.submit(owner_says("o1", "hello")).await.unwrap();
    route.tick().await.unwrap();

    settle(&route, &rig.host, "o1", finished("hi there")).await;
    route.tick().await.unwrap();

    let mut delivered = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let MessageEvent::Delivered(delivery) = event {
            delivered.push(delivery);
        }
    }
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].request_id, "o1");
    assert_eq!(delivered[0].reply, "hi there");
}

/// An internal question whose asker reads the answer itself (the project brief) is posted
/// nowhere; hub events are reported instead (`Reply::Report`, tests below).
#[tokio::test]
async fn a_silent_internal_question_is_never_posted() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let mut events = route.subscribe();
    route
        .submit(event("e1", None, "worker finished"))
        .await
        .unwrap();
    route.tick().await.unwrap();

    settle(&route, &rig.host, "e1", finished("nothing for the owner")).await;

    assert_eq!(state_of(&route, "e1").await, MessageState::Finished);
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, MessageEvent::Delivered(_)),
            "the asker reads the answer by its request id"
        );
    }
}

#[tokio::test]
async fn a_typed_message_that_the_daemon_cannot_account_for_becomes_uncertain() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "hello")).await.unwrap();
    rig.host.state().answers.push_back(Handover::Unknown {
        code: "DAEMON_RESTARTED".to_owned(),
        message: "the daemon restarted".to_owned(),
    });

    route.tick().await.unwrap();

    assert_eq!(state_of(&route, "o1").await, MessageState::Uncertain);
    route.tick().await.unwrap();
    assert_eq!(handed_ids(&rig.host), vec!["o1".to_owned()], "never rerun");
}

#[tokio::test]
async fn a_refused_handover_keeps_its_place_ahead_of_later_messages() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "first")).await.unwrap();
    route.submit(owner_says("o2", "second")).await.unwrap();
    rig.host.state().answers.push_back(Handover::Refused {
        code: "PANE_BUSY".to_owned(),
        message: "the pane took no input".to_owned(),
    });

    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Accepted);
    assert_eq!(state_of(&route, "o2").await, MessageState::Accepted);

    route.tick().await.unwrap();
    assert_eq!(
        handed_ids(&rig.host),
        vec!["o1".to_owned(), "o1".to_owned()],
        "the refused message is offered again before the later one"
    );
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    assert_eq!(state_of(&route, "o2").await, MessageState::Accepted);
}

#[tokio::test]
async fn a_request_conflict_handover_settles_uncertain_without_blocking_later_messages() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "first")).await.unwrap();
    route.submit(owner_says("o2", "second")).await.unwrap();
    rig.host.state().answers.push_back(Handover::Refused {
        code: "REQUEST_CONFLICT".to_owned(),
        message: "the request id already names another message".to_owned(),
    });

    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Uncertain);
    assert_eq!(state_of(&route, "o2").await, MessageState::Accepted);

    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o2").await, MessageState::Typed);
    assert_eq!(
        handed_ids(&rig.host),
        vec!["o1".to_owned(), "o2".to_owned()],
        "the conflicted message is never retried and does not block later ones"
    );
}

#[tokio::test]
async fn stop_ends_only_its_sessions_turn_and_only_for_its_sender_or_the_owner() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    let session = |id: &'static str| {
        let route = &route;
        async move { route.message(id).await.unwrap().unwrap().session }
    };
    let (owner_session, channel_session) = (session("o1").await, session("m1").await);
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    assert_eq!(state_of(&route, "m1").await, MessageState::Typed);

    let stranger = SenderIn::Person("slack:T1:USTRANGER".to_owned());
    let refused = route.stop(&channel_session, &stranger).await;
    assert_eq!(refused.unwrap_err().code, STOP_NOT_ALLOWED);
    assert_eq!(state_of(&route, "m1").await, MessageState::Typed);
    // Read before the stop: Stop restarts the session's pane (B-B1).
    let owner_pane = rig
        .sessions
        .load(&owner_session)
        .await
        .unwrap()
        .pane
        .unwrap();

    let stopped = route
        .stop(&owner_session, &SenderIn::Person(OWNER.to_owned()))
        .await
        .unwrap();
    assert_eq!(stopped.as_deref(), Some("o1"));
    assert_eq!(state_of(&route, "o1").await, MessageState::Cancelled);
    assert_eq!(
        state_of(&route, "m1").await,
        MessageState::Typed,
        "another session's turn runs on"
    );
    assert_eq!(
        rig.host.state().interrupts,
        vec![(owner_pane, "o1".to_owned())]
    );

    // The member stops the turn he asked for; nothing runs in the owner's session any more.
    let own = route
        .stop(&channel_session, &SenderIn::Person(MEMBER.to_owned()))
        .await
        .unwrap();
    assert_eq!(own.as_deref(), Some("m1"));
    assert_eq!(
        route
            .stop(&owner_session, &SenderIn::Person(OWNER.to_owned()))
            .await
            .unwrap(),
        None
    );
}

/// The live defect: an agent that goes on after Stop's keys (its command ran on in the background)
/// kept the pane working, and the next message waited minutes. Stop now restarts the session's
/// process resuming its conversation, settles the turn as stopped, and hands the next message.
#[tokio::test]
async fn a_stop_the_agent_ignores_restarts_the_pane_and_the_next_message_goes_on() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    route
        .submit(owner_says("o2", "and then this"))
        .await
        .unwrap();
    rig.host.state().interrupt_ignored = true;
    let session = route.message("o1").await.unwrap().unwrap().session;
    let launches = rig.host.state().launches.len();

    // While the stop waits for the pane, the row reads "stopping" from its typed field.
    let watch = async {
        loop {
            let message = route.message("o1").await.unwrap().unwrap();
            if message.stopping || message.state.is_final() {
                return message.stopping;
            }
            tokio::task::yield_now().await;
        }
    };
    let owner = SenderIn::Person(OWNER.to_owned());
    let (stopped, seen_stopping) = tokio::join!(route.stop(&session, &owner), watch);
    let stopped = stopped.unwrap();

    assert!(
        seen_stopping,
        "the row says stopping until the stop is confirmed"
    );
    assert_eq!(stopped.as_deref(), Some("o1"));
    assert_eq!(rig.host.state().interrupts.len(), 1);
    assert_eq!(state_of(&route, "o1").await, MessageState::Cancelled);
    assert!(!route.message("o1").await.unwrap().unwrap().stopping);
    assert_eq!(
        rig.host.state().stopped.len(),
        1,
        "the restart closes the old process as a stop, so what the turn started ends too"
    );
    let relaunched = rig.host.state().launches.clone();
    assert_eq!(relaunched.len(), launches + 1, "a fresh process");
    assert!(
        relaunched.last().unwrap().resume.is_some(),
        "that resumes the conversation"
    );
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o2").await, MessageState::Typed);
}

/// M1: an interrupt call that fails is keys that did not work: the stop restarts the pane
/// (closed as a stop) and settles the turn instead of returning the error to the owner.
#[tokio::test]
async fn a_stop_whose_interrupt_fails_still_restarts_the_pane() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    rig.host.state().interrupt_fails = true;
    let session = route.message("o1").await.unwrap().unwrap().session;
    let launches = rig.host.state().launches.len();

    let stopped = route
        .stop(&session, &SenderIn::Person(OWNER.to_owned()))
        .await
        .unwrap();

    assert_eq!(stopped.as_deref(), Some("o1"));
    assert_eq!(state_of(&route, "o1").await, MessageState::Cancelled);
    assert!(!route.message("o1").await.unwrap().unwrap().stopping);
    assert_eq!(rig.host.state().launches.len(), launches + 1);
    assert_eq!(rig.host.state().stopped.len(), 1);
}

/// The live defect of sps-iv4: the keys ended the turn (the daemon settled it as stopped), but the
/// command the agent had moved to the background ran on, so the agent kept reporting itself
/// working and the daemon held the next message as AGENT_BUSY for minutes. A stop whose turn
/// ended while the pane still works restarts the process, which ends that command.
#[tokio::test]
async fn a_stop_that_leaves_background_work_restarts_the_pane_and_the_next_message_goes_on() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    route
        .submit(owner_says("o2", "and then this"))
        .await
        .unwrap();
    let message = route.message("o1").await.unwrap().unwrap();
    let pane = rig
        .sessions
        .load(&message.session)
        .await
        .unwrap()
        .pane
        .expect("the typed turn's pane");
    let mut working = rig.host.state().panes[&pane].clone();
    working.activity = crate::supervisor::pane_host::PaneActivity::Working;
    rig.host.set_reading(&pane, Some(working));
    let launches = rig.host.state().launches.len();

    let owner = SenderIn::Person(OWNER.to_owned());
    let stopped = route.stop(&message.session, &owner).await.unwrap();

    assert_eq!(stopped.as_deref(), Some("o1"));
    assert_eq!(state_of(&route, "o1").await, MessageState::Cancelled);
    assert_eq!(
        rig.host.state().stopped,
        vec![pane],
        "the pane that still works after the turn ended is closed as a stop"
    );
    let relaunched = rig.host.state().launches.clone();
    assert_eq!(relaunched.len(), launches + 1, "a fresh process");
    assert!(relaunched.last().unwrap().resume.is_some());
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o2").await, MessageState::Typed);
}

/// B-B1: the keys ended the turn and the agent reports itself idle (maho and claude do at every
/// turn's end) while a command the turn moved to the background runs on. Nothing the hub reads
/// tells that command apart, so Stop restarts the pane anyway: the command ends with the old
/// process and the conversation is resumed. This test replaced one that pinned the old rule (an
/// idle report keeps the process), which is the defect: that rule left the work running.
#[tokio::test]
async fn a_stop_ends_background_work_the_idle_agent_does_not_report() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    let message = route.message("o1").await.unwrap().unwrap();
    let pane = rig
        .sessions
        .load(&message.session)
        .await
        .unwrap()
        .pane
        .expect("the typed turn's pane");
    let launches = rig.host.state().launches.len();

    let owner = SenderIn::Person(OWNER.to_owned());
    route.stop(&message.session, &owner).await.unwrap();

    assert_eq!(state_of(&route, "o1").await, MessageState::Cancelled);
    assert_eq!(rig.host.state().stopped, vec![pane], "closed as a stop");
    let relaunched = rig.host.state().launches.clone();
    assert_eq!(relaunched.len(), launches + 1, "a fresh process");
    assert!(
        relaunched.last().unwrap().resume.is_some(),
        "that resumes the conversation"
    );
}

/// Stop everything gives each running supervisor turn the single Stop.
#[tokio::test]
async fn stop_everything_stops_the_supervisor_turns_like_the_single_stop() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);

    let (stopped, failed) = route.stop_every_turn().await;

    assert_eq!((stopped, failed), (1, Vec::<String>::new()));
    assert_eq!(rig.host.state().interrupts.len(), 1);
    assert_eq!(state_of(&route, "o1").await, MessageState::Cancelled);
}

/// R2A-3: a hub-event turn ran with no owner authority, so the owner's next turn in that pane
/// starts in a fresh process that resumes the conversation, never beside a process the event
/// turn left behind. Turns of the same rank after it share the process, as before.
#[tokio::test]
async fn the_owners_turn_after_a_hub_event_turn_gets_a_fresh_process() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(event("e1", None, "lane: the build broke"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "e1").await, MessageState::Typed);
    settle(&route, &rig.host, "e1", finished("noted")).await;
    let first = rig.host.state().launches.len();

    route.submit(owner_says("o1", "what now?")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    {
        let state = rig.host.state();
        assert_eq!(state.closed.len(), 1, "the event turn's process is ended");
        assert_eq!(state.launches.len(), first + 1);
        assert_eq!(
            state.launches.last().unwrap().resume.as_deref(),
            Some("conversation-pane-1"),
            "the conversation goes on"
        );
    }
    settle(&route, &rig.host, "o1", finished("this")).await;

    route.submit(owner_says("o2", "and then?")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o2").await, MessageState::Typed);
    assert_eq!(
        rig.host.state().closed.len(),
        1,
        "an owner turn after an owner turn keeps its process"
    );
}

/// A restart a message was given is never demanded again for it: the owner's message after a
/// hub-event turn whose first hand-over the fresh pane refused is handed again into that same
/// pane. The old rule compared only ranks, so each retry restarted the pane again, for ever.
#[tokio::test]
async fn a_fresh_process_once_given_is_not_demanded_again() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(event("e1", None, "lane: the build broke"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "e1", finished("noted")).await;
    let first = rig.host.state().launches.len();
    rig.host.state().answers.push_back(Handover::Refused {
        code: "PANE_BUSY".to_owned(),
        message: "the pane took no input".to_owned(),
    });

    route.submit(owner_says("o1", "what now?")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Accepted);
    route.tick().await.unwrap();

    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    let state = rig.host.state();
    assert_eq!(state.launches.len(), first + 1, "one restart");
    assert_eq!(state.closed.len(), 1);
}

/// D-C: in a shared channel everybody, the owner included, has the channel's rights, so the
/// owner's message after a member's turn is answered once in the same pane. The live defect
/// restarted the channel's pane every few seconds and the message never ran.
#[tokio::test]
async fn the_owners_message_after_a_members_turn_runs_once_in_the_channels_pane() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "m1").await, MessageState::Typed);
    let session = route.message("m1").await.unwrap().unwrap().session;
    let pane = rig.sessions.load(&session).await.unwrap().pane;
    settle(&route, &rig.host, "m1", finished("looked")).await;
    let launches = rig.host.state().launches.len();

    let owner = SenderIn::Person(OWNER.to_owned());
    let sent = route
        .submit(from(owner, "o1", "and now this", in_channel("C1")))
        .await
        .unwrap();
    assert_eq!(sent.session, session, "the channel's one session");
    route.tick().await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    settle(&route, &rig.host, "o1", finished("done")).await;

    assert_eq!(state_of(&route, "o1").await, MessageState::Finished);
    assert_eq!(rig.sessions.load(&session).await.unwrap().pane, pane);
    assert_eq!(
        handed_ids(&rig.host),
        vec!["m1".to_owned(), "o1".to_owned()],
        "each message handed over once"
    );
    let state = rig.host.state();
    assert_eq!(state.launches.len(), launches, "never restarted");
    assert!(state.closed.is_empty(), "{:?}", state.closed);
}

#[tokio::test]
async fn after_a_restart_a_running_turn_is_followed_and_settled() {
    let rig = rig(true).await;
    let before = route_of(&rig);
    before.submit(owner_says("o1", "hello")).await.unwrap();
    before.tick().await.unwrap();
    assert_eq!(state_of(&before, "o1").await, MessageState::Typed);
    drop(before);

    let after = route_of(&rig);
    after.reconcile().await.unwrap();
    settle(&after, &rig.host, "o1", finished("hi")).await;

    assert_eq!(state_of(&after, "o1").await, MessageState::Finished);
    assert_eq!(handed_ids(&rig.host), vec!["o1".to_owned()]);
}

#[tokio::test]
async fn only_the_sender_or_the_owner_cancels_a_waiting_message() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let channel = || {
        app(Place::Channel {
            address: "slack:T1:C1".to_owned(),
        })
    };
    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m1",
            "please look",
            channel(),
        ))
        .await
        .unwrap();
    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m2",
            "and this",
            channel(),
        ))
        .await
        .unwrap();

    let stranger = route
        .cancel("m1", &SenderIn::Person("slack:T1:USTRANGER".to_owned()))
        .await;
    route
        .cancel("m1", &SenderIn::Person(MEMBER.to_owned()))
        .await
        .unwrap();
    route
        .cancel("m2", &SenderIn::Person(OWNER.to_owned()))
        .await
        .unwrap();

    assert_eq!(stranger.unwrap_err().code, STOP_NOT_ALLOWED);
    assert_eq!(state_of(&route, "m1").await, MessageState::Cancelled);
    assert_eq!(state_of(&route, "m2").await, MessageState::Cancelled);
}

#[tokio::test]
async fn an_edit_replaces_a_waiting_message_whole_or_not_at_all() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let channel = || {
        app(Place::Channel {
            address: "slack:T1:C1".to_owned(),
        })
    };
    let member = || SenderIn::Person(MEMBER.to_owned());
    route
        .submit(from(member(), "m1", "please look", channel()))
        .await
        .unwrap();

    let empty = route
        .replace("m1", &member(), from(member(), "m2", " ", channel()))
        .await;
    assert_eq!(empty.unwrap_err().code, MESSAGE_INVALID);
    let stranger = SenderIn::Person("slack:T1:USTRANGER".to_owned());
    let refused = route
        .replace(
            "m1",
            &stranger,
            from(stranger.clone(), "m2", "mine", channel()),
        )
        .await;
    assert_eq!(refused.unwrap_err().code, STOP_NOT_ALLOWED);
    assert_eq!(state_of(&route, "m1").await, MessageState::Accepted);
    assert!(route.message("m2").await.unwrap().is_none());

    let edited = route
        .replace(
            "m1",
            &member(),
            from(member(), "m2", "please look twice", channel()),
        )
        .await
        .unwrap();
    assert!(!edited.repeated);
    assert_eq!(state_of(&route, "m1").await, MessageState::Cancelled);
    assert_eq!(state_of(&route, "m2").await, MessageState::Accepted);

    let again = route
        .replace(
            "m1",
            &member(),
            from(member(), "m2", "please look twice", channel()),
        )
        .await
        .unwrap();
    assert!(again.repeated);
    let late = route
        .replace("m1", &member(), from(member(), "m3", "other", channel()))
        .await;
    assert_eq!(late.unwrap_err().code, MESSAGE_UNKNOWN);
    assert!(route.message("m3").await.unwrap().is_none());
}

#[tokio::test]
async fn a_waiting_message_that_must_not_run_is_failed_with_its_reason_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let member = || SenderIn::Person(MEMBER.to_owned());
    route
        .submit(from(
            member(),
            "m1",
            "see the file",
            app(Place::Channel {
                address: "slack:T1:C1".to_owned(),
            }),
        ))
        .await
        .unwrap();
    let waiting = route.waiting().await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].0, "m1");
    assert_eq!(waiting[0].2, "see the file");

    assert!(route
        .fail_waiting("m1", "its files stayed behind")
        .await
        .unwrap());
    let failed = route.message("m1").await.unwrap().unwrap();
    assert_eq!(failed.state, MessageState::Failed);
    assert_eq!(failed.detail.as_deref(), Some("its files stayed behind"));
    assert!(route.waiting().await.unwrap().is_empty());
    assert!(
        !route.fail_waiting("m1", "again").await.unwrap(),
        "a settled message is left as it is"
    );
    assert!(!route.fail_waiting("unknown", "x").await.unwrap());
}

#[tokio::test]
async fn without_an_owner_a_persons_message_progresses_and_owner_work_waits() {
    let rig = rig(false).await;
    let route = route_of(&rig);
    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m1",
            "please look",
            app(Place::Private),
        ))
        .await
        .unwrap();
    route
        .submit(event("e1", None, "the owner's schedule fired"))
        .await
        .unwrap();

    route.tick().await.unwrap();

    assert_eq!(handed_ids(&rig.host), vec!["m1".to_owned()]);
    assert_eq!(state_of(&route, "e1").await, MessageState::Accepted);
}

#[tokio::test]
async fn a_webhook_message_fails_with_the_reason_when_no_read_only_launch_is_proven() {
    let rig = rig(true).await;
    rig.host
        .state()
        .no_read_only
        .insert(super::super::pane_session::DEFAULT_AGENT.to_owned());
    let route = route_of(&rig);
    route
        .submit(from(
            SenderIn::Webhook("ci".to_owned()),
            "w1",
            "build failed",
            app(Place::Private),
        ))
        .await
        .unwrap();

    route.tick().await.unwrap();

    let message = route.message("w1").await.unwrap().unwrap();
    assert_eq!(message.state, MessageState::Failed);
    assert!(matches!(
        message.result,
        Some(TurnOutcome::Failed { ref code, .. }) if code == AGENT_UNSUPPORTED
    ));
    assert!(rig.host.state().launches.is_empty());
}

#[tokio::test]
async fn an_idle_person_pane_is_parked_keeping_its_conversation_and_a_busy_one_is_not() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let person = |request_id: &str| {
        from(
            SenderIn::Person(MEMBER.to_owned()),
            request_id,
            "please look",
            app(Place::Private),
        )
    };
    route.submit(person("m1")).await.unwrap();
    route.tick().await.unwrap();
    let session = route.message("m1").await.unwrap().unwrap().session;
    assert_eq!(
        rig.sessions.load(&session).await.unwrap().state,
        SessionState::Live
    );

    // A typed message keeps the pane open.
    assert!(!route.park(&session).await.unwrap());
    assert!(route.park_idle(Duration::ZERO).await.unwrap().is_empty());

    settle(&route, &rig.host, "m1", finished("looked")).await;
    let conversation = rig.sessions.load(&session).await.unwrap().conversation;
    // Times are compared as whole seconds: idle means settled in an earlier one.
    sqlx::query("UPDATE supervisor_messages SET settled_at = '2000-01-01T00:00:00Z'")
        .execute(&rig.pool)
        .await
        .unwrap();
    assert_eq!(
        route.park_idle(Duration::ZERO).await.unwrap(),
        vec![session.clone()]
    );
    let parked = rig.sessions.load(&session).await.unwrap();
    assert_eq!(parked.state, SessionState::Idle);
    assert!(parked.pane.is_none());
    assert_eq!(parked.conversation, conversation);
    assert!(
        !route.park(&session).await.unwrap(),
        "nothing left to close"
    );

    // Its next message brings it back.
    route.submit(person("m2")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(
        handed_ids(&rig.host),
        vec!["m1".to_owned(), "m2".to_owned()]
    );
}

#[tokio::test]
async fn parking_leaves_the_owner_session_and_a_stopped_session_as_they_are() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "hello")).await.unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", finished("hi")).await;
    let owner = route.message("o1").await.unwrap().unwrap().session;
    assert!(!route.park(&owner).await.unwrap());

    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m1",
            "please look",
            app(Place::Private),
        ))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "m1", finished("looked")).await;
    let person = route.message("m1").await.unwrap().unwrap().session;
    rig.sessions.stop(&person).await.unwrap();

    assert!(route.park_idle(Duration::ZERO).await.unwrap().is_empty());
    assert!(!route.park(&person).await.unwrap());
    assert_eq!(
        rig.sessions.load(&person).await.unwrap().state,
        SessionState::Stopped
    );
    assert_eq!(
        rig.sessions.load(&owner).await.unwrap().state,
        SessionState::Live
    );
}

#[tokio::test]
async fn a_message_for_a_stopped_session_waits_and_its_sender_is_told_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let messenger = Origin {
        surface: ChannelProvider::DESKTOP,
        place: Place::Private,
        reply: Reply::Messenger {
            session: SessionKey::new("slack", Some("T1"), "D1", None::<String>, ""),
        },
    };
    let person = |request_id: &str| {
        from(
            SenderIn::Person(MEMBER.to_owned()),
            request_id,
            "please look",
            messenger.clone(),
        )
    };
    route.submit(person("m1")).await.unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "m1", finished("looked")).await;
    let session = route.message("m1").await.unwrap().unwrap().session;
    rig.sessions.stop(&session).await.unwrap();
    let outbox = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&rig.pool)
            .await
            .unwrap()
    };
    let before = outbox().await;

    route.submit(person("m2")).await.unwrap();
    route.tick().await.unwrap();
    route.tick().await.unwrap();

    assert_eq!(state_of(&route, "m2").await, MessageState::Accepted);
    assert_eq!(outbox().await, before + 1, "the sender is told once");
    assert_eq!(
        rig.sessions.load(&session).await.unwrap().state,
        SessionState::Stopped
    );
    assert_eq!(handed_ids(&rig.host), vec!["m1".to_owned()]);

    route
        .start_session(&session, &SenderIn::Person(OWNER.to_owned()))
        .await
        .unwrap();
    route.tick().await.unwrap();
    assert_eq!(
        handed_ids(&rig.host),
        vec!["m1".to_owned(), "m2".to_owned()]
    );
}

fn in_thread(thread: &str) -> Origin {
    Origin {
        surface: ChannelProvider::messenger("slack"),
        place: Place::Channel {
            address: "slack:T1:C1".to_owned(),
        },
        reply: Reply::Messenger {
            session: SessionKey::new("slack", Some("T1"), "C1", Some(thread), ""),
        },
    }
}

fn in_channel(channel: &str) -> Origin {
    Origin {
        surface: ChannelProvider::DESKTOP,
        place: Place::Channel {
            address: format!("slack:T1:{channel}"),
        },
        reply: Reply::Messenger {
            session: SessionKey::new("slack", Some("T1"), channel, Some("1.0"), ""),
        },
    }
}

fn member_in(channel: &str, request_id: &str, member: &str) -> Submission {
    from(
        SenderIn::Person(member.to_owned()),
        request_id,
        "please look",
        in_channel(channel),
    )
}

#[tokio::test]
async fn each_channel_has_its_own_session_and_none_is_the_owners() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "hello")).await.unwrap();
    route.submit(member_in("C1", "c1", MEMBER)).await.unwrap();
    route.submit(member_in("C2", "c2", MEMBER)).await.unwrap();
    route.submit(member_in("C1", "c1b", OWNER)).await.unwrap();
    let session = |id: &'static str| {
        let route = &route;
        async move { route.message(id).await.unwrap().unwrap().session }
    };
    let (owner, c1, c2, c1b) = (
        session("o1").await,
        session("c1").await,
        session("c2").await,
        session("c1b").await,
    );
    assert_ne!(c1, c2);
    assert_ne!(c1, owner);
    assert_ne!(c2, owner);
    assert_eq!(
        c1, c1b,
        "the owner's message in a channel goes to that channel's session"
    );
}

#[tokio::test]
async fn members_of_one_channel_are_handed_over_in_the_order_they_wrote() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.submit(member_in("C1", "m2", OWNER)).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(handed_ids(&rig.host), vec!["m1".to_owned()]);
    settle(&route, &rig.host, "m1", finished("done")).await;
    route.tick().await.unwrap();
    assert_eq!(
        handed_ids(&rig.host),
        vec!["m1".to_owned(), "m2".to_owned()]
    );
}

#[tokio::test]
async fn a_held_prompt_in_a_channel_pane_waits_for_the_owner_and_no_member_answers_it() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    let session = route.message("m1").await.unwrap().unwrap().session;
    let pane = rig.sessions.load(&session).await.unwrap().pane.unwrap();
    {
        let mut state = rig.host.state();
        let reading = state.panes.get_mut(&pane).unwrap();
        reading.prompt_open = true;
        reading.prompt_id = Some("approve-deploy".to_owned());
    }
    let outbox = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&rig.pool)
            .await
            .unwrap()
    };
    let before = outbox().await;
    route.submit(member_in("C1", "m2", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    route.tick().await.unwrap();

    assert_eq!(
        handed_ids(&rig.host),
        vec!["m1".to_owned()],
        "a member never answers the prompt"
    );
    assert!(rig.host.state().steered.is_empty());
    assert_eq!(state_of(&route, "m2").await, MessageState::Accepted);
    assert_eq!(
        outbox().await,
        before + 1,
        "the channel is told once that it waits for the owner"
    );
}

/// The owner's direct messages with the bot, where owner-urgent hub events go.
fn owner_dm() -> SessionKey {
    SessionKey::new("slack", None::<String>, "D0DM", None::<String>, "U0OWNER")
}

/// The app conversation work ordered from the app reports to.
fn app_lead() -> SessionKey {
    SessionKey::new("desktop", None::<String>, "owner", None::<String>, "owner")
}

/// The thread of a shared channel work was ordered in.
fn channel_thread() -> SessionKey {
    SessionKey::new("slack", Some("T1"), "C1", Some("1.1"), "")
}

const EVENTS: &str = "[LANE_EVENT]\n- done_claimed: the build lane finished";

fn hub_events(request_id: &str, key: SessionKey, urgent: bool) -> Submission {
    from(
        SenderIn::Internal {
            source: crate::supervisor::system_work::SYSTEM_TURN_SOURCE.to_owned(),
            goal: None,
        },
        request_id,
        EVENTS,
        Origin {
            surface: ChannelProvider::SYSTEM,
            place: Place::Private,
            reply: Reply::Report {
                session: key,
                urgent,
            },
        },
    )
}

/// The system-turn reports the gate decided: (topic, salience, decision), oldest first.
async fn reports(pool: &SqlitePool) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT topic_key, salience, decision FROM report_suppressions
          WHERE source = 'system_turn' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The queued chat posts: (session key, text), oldest first.
async fn outbox(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT session_key, text FROM chat_outbox ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Runs one batch of hub events addressed to `key` to the end `outcome`.
async fn run_events(key: SessionKey, urgent: bool, outcome: TurnOutcome) -> Rig {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(hub_events("e1", key, urgent)).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(handed_ids(&rig.host), vec!["e1".to_owned()]);
    settle(&route, &rig.host, "e1", outcome).await;
    rig
}

#[tokio::test]
async fn finished_failed_and_blocked_work_is_reported_where_it_was_ordered() {
    let failed = || TurnOutcome::Failed {
        code: "AGENT_EXITED".to_owned(),
        message: "the agent exited".to_owned(),
    };
    for (key, urgent) in [
        (owner_dm(), true),
        (app_lead(), false),
        (channel_thread(), false),
    ] {
        let target = key.storage_key();
        let salience = if urgent { "action" } else { "fyi" };
        for (case, outcome, topic) in [
            (
                "finished",
                finished("빌드가 끝났고 테스트 120개가 통과했습니다."),
                "system_turn",
            ),
            (
                "blocked",
                finished("배포하려면 승인이 필요합니다. 승인해 주세요."),
                "system_turn",
            ),
            ("failed", failed(), "system_turn_unhandled"),
        ] {
            let rig = run_events(key.clone(), urgent, outcome).await;
            let decided = reports(&rig.pool).await;
            assert_eq!(decided.len(), 1, "{case} for {target}: {decided:?}");
            assert!(
                decided[0].0.starts_with(&format!("{topic}:{target}:")),
                "{case} for {target}: {decided:?}"
            );
            assert_eq!(decided[0].1, salience, "{case} for {target}");
            let queued = outbox(&rig.pool).await;
            if urgent {
                assert_eq!(queued.len(), 1, "{case}: the owner hears it at once");
                assert_eq!(queued[0].0, target);
                if case == "failed" {
                    assert!(
                        queued[0].1.contains("done_claimed"),
                        "the events as received"
                    );
                }
            } else {
                assert!(
                    queued.is_empty(),
                    "{case} for {target} waits for the digest"
                );
                assert_eq!(decided[0].2, "digest", "{case} for {target}");
            }
        }
    }
}

#[tokio::test]
async fn a_silent_answer_to_hub_events_reports_nothing() {
    let rig = run_events(owner_dm(), true, finished("[SILENT]")).await;
    assert!(reports(&rig.pool).await.is_empty());
    assert!(outbox(&rig.pool).await.is_empty());
    let post_state: String =
        sqlx::query_scalar("SELECT post_state FROM supervisor_messages WHERE request_id = 'e1'")
            .fetch_one(&rig.pool)
            .await
            .unwrap();
    assert_eq!(post_state, "none");
}

#[tokio::test]
async fn hub_events_of_a_stopped_or_unknown_turn_are_reported_as_received() {
    for outcome in [
        TurnOutcome::Stopped,
        TurnOutcome::Unknown {
            reason: Some("the daemon restarted".to_owned()),
        },
    ] {
        let rig = run_events(owner_dm(), true, outcome).await;
        let decided = reports(&rig.pool).await;
        assert_eq!(decided.len(), 1, "{decided:?}");
        assert!(decided[0].0.starts_with(&format!(
            "system_turn_unhandled:{}:",
            owner_dm().storage_key()
        )));
        let queued = outbox(&rig.pool).await;
        assert_eq!(queued.len(), 1);
        assert!(queued[0].1.contains("done_claimed"));
    }
}

#[tokio::test]
async fn an_urgent_event_reaches_the_owner_dm_at_once() {
    let rig = run_events(
        owner_dm(),
        true,
        finished("결제 승인 요청이 왔습니다. 오늘 마감입니다."),
    )
    .await;
    let decided = reports(&rig.pool).await;
    assert_eq!(
        decided
            .iter()
            .map(|(_, salience, decision)| (salience.as_str(), decision.as_str()))
            .collect::<Vec<_>>(),
        vec![("action", "sent")]
    );
    let queued = outbox(&rig.pool).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0, owner_dm().storage_key());
    assert!(queued[0].1.contains("결제 승인"));
}

#[tokio::test]
async fn a_restart_between_the_turns_end_and_its_report_reports_once() {
    let rig = rig(true).await;
    let before = route_of(&rig);
    before
        .submit(hub_events("e1", owner_dm(), true))
        .await
        .unwrap();
    before.tick().await.unwrap();
    assert_eq!(state_of(&before, "e1").await, MessageState::Typed);
    // The turn ends while the hub is down: nothing was reported yet.
    drop(before);

    let after = route_of(&rig);
    after.reconcile().await.unwrap();
    settle(&after, &rig.host, "e1", finished("빌드가 끝났습니다.")).await;
    assert_eq!(reports(&rig.pool).await.len(), 1);
    drop(after);

    // Another restart after the report was queued and before the delivery loop posted it.
    let again = route_of(&rig);
    again.reconcile().await.unwrap();
    again.tick().await.unwrap();
    assert_eq!(reports(&rig.pool).await.len(), 1, "never reported twice");
    let queued = outbox(&rig.pool).await;
    assert_eq!(queued.len(), 1, "the outbox posts it once");
    assert_eq!(handed_ids(&rig.host), vec!["e1".to_owned()], "never rerun");
}

#[tokio::test]
async fn hub_events_for_a_shared_channel_run_in_that_channels_session() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let address = SessionKey::new("slack", Some("T1"), "C1", None::<String>, "").storage_key();
    let member = route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m1",
            "please look",
            Origin {
                surface: ChannelProvider::messenger("slack"),
                place: Place::Channel { address },
                reply: Reply::Messenger {
                    session: channel_thread(),
                },
            },
        ))
        .await
        .unwrap();

    let events = route
        .submit(hub_events("e1", channel_thread(), false))
        .await
        .unwrap();
    let owners = route
        .submit(hub_events("e2", owner_dm(), true))
        .await
        .unwrap();

    assert_eq!(
        events.session, member.session,
        "the owner's session never writes there"
    );
    assert_ne!(events.session, DEFAULT_SESSION);
    assert_eq!(owners.session, DEFAULT_SESSION);
}

/// A used-up limit is asked once, where a message is handed to its pane: a person's message is
/// refused with the reason in the owner's language, hub-made work waits and is handed over once
/// when the limit is lifted.
#[tokio::test]
async fn a_used_up_limit_refuses_a_person_and_holds_internal_work_until_it_is_lifted() {
    use super::super::usage_limits::{may_start, set_limit, use_up_today, Scope};
    let rig = rig(true).await;
    let route = route_of(&rig);
    use_up_today(&rig.pool).await;
    let why = may_start(&rig.pool, "")
        .await
        .unwrap()
        .expect("the limit holds");
    route.submit(owner_says("o1", "status?")).await.unwrap();
    route
        .submit(event("e1", None, "worker finished"))
        .await
        .unwrap();

    route.tick().await.unwrap();
    route.tick().await.unwrap();

    assert!(handed_ids(&rig.host).is_empty());
    let refused = route.message("o1").await.unwrap().unwrap();
    assert_eq!(refused.state, MessageState::Failed);
    assert!(!refused.reply.unwrap_or_default().contains(&why));
    assert_eq!(state_of(&route, "e1").await, MessageState::Accepted);

    set_limit(&rig.pool, Scope::Day, None).await.unwrap();
    route.tick().await.unwrap();
    route.tick().await.unwrap();

    assert_eq!(handed_ids(&rig.host), vec!["e1".to_owned()]);
}

#[tokio::test]
async fn a_person_s_too_long_message_is_refused_and_hub_text_is_cut() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let long = "x".repeat(MAX_TEXT_CHARS + 1);

    let refused = route.submit(owner_says("o1", &long)).await.unwrap_err();
    assert_eq!(refused.code, MESSAGE_TOO_LONG);
    assert!(route.message("o1").await.unwrap().is_none());

    route.submit(event("e1", None, &long)).await.unwrap();
    let kept = route.message("e1").await.unwrap().unwrap();
    assert!(kept.text.chars().count() <= MAX_TEXT_CHARS);
    assert!(
        route
            .submit(event("e1", None, &long))
            .await
            .unwrap()
            .repeated
    );
}

#[test]
fn a_known_failure_detail_is_worded_in_the_owner_s_language() {
    let text = reply_text(MessageState::Failed, None, Some(FILES_LEFT_BEHIND));
    assert!(!text.contains(FILES_LEFT_BEHIND));
}

fn in_thread_from(principal: &str, request_id: &str, text: &str) -> Submission {
    from(
        SenderIn::Person(principal.to_owned()),
        request_id,
        text,
        in_thread("1.1"),
    )
}

async fn delivered(events: &mut broadcast::Receiver<MessageEvent>) -> Vec<Delivery> {
    let mut delivered = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let MessageEvent::Delivered(delivery) = event {
            delivered.push(delivery);
        }
    }
    delivered
}

/// C1-09: a steer is typed into the running turn without an interrupt. The turn is shared, its
/// answer is read by the steered request and each message gets the reply once.
#[tokio::test]
async fn a_steer_joins_the_running_turn_and_both_get_its_reply_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let mut events = route.subscribe();
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);

    let steered = route
        .steer(owner_says("o2", "also run the linter"))
        .await
        .unwrap();
    assert_eq!(steered.joined.as_deref(), Some("o1"));
    assert_eq!(steered.state, MessageState::Typed);
    assert!(
        rig.host.state().interrupts.is_empty(),
        "a steer never interrupts"
    );
    assert_eq!(handed_ids(&rig.host), vec!["o1".to_owned()]);
    let typed = rig.host.state().steered[0].2.clone();
    assert!(
        typed.contains("request: o2") && typed.contains("[Owner local time:"),
        "{typed}"
    );

    rig.host.set_result("o2", finished("work done, lint clean"));
    // The first step starts the watch of the steered request, the next one settles.
    route.tick().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), route.wake.notified())
        .await
        .expect("the result task wakes the route");
    route.tick().await.unwrap();
    route.tick().await.unwrap();

    assert_eq!(state_of(&route, "o1").await, MessageState::Finished);
    assert_eq!(state_of(&route, "o2").await, MessageState::Finished);
    let replies: Vec<(String, String)> = delivered(&mut events)
        .await
        .into_iter()
        .map(|delivery| (delivery.request_id, delivery.reply))
        .collect();
    assert_eq!(
        replies
            .iter()
            .filter(|(_, reply)| reply == "work done, lint clean")
            .count(),
        replies.len(),
        "{replies:?}"
    );
    assert!(!replies.is_empty());
}

/// The resumes of `first` that the route stored, in order.
async fn resumes_of(pool: &SqlitePool, first: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT request_id FROM supervisor_messages WHERE request_id LIKE ? || ':resume:%' ORDER BY seq",
    )
    .bind(first)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn uncertain() -> TurnOutcome {
    TurnOutcome::Unknown {
        reason: Some("the daemon restarted".to_owned()),
    }
}

/// Retry card join (decision 10): an uncertain messenger turn is never run again by the route on
/// its own; the owner's press releases exactly one resume, whichever comes first, the route's
/// step or the press, and a second press or a later step adds none.
#[tokio::test]
async fn a_retry_press_and_the_routes_own_release_run_an_uncertain_message_once() {
    // The route's step first: it releases nothing while the message waits for a press.
    let first = rig(true).await;
    let route = route_of(&first);
    route
        .submit(in_thread_from(OWNER, "o1", "deploy it"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &first.host, "o1", uncertain()).await;
    route.tick().await.unwrap();
    assert!(
        resumes_of(&first.pool, "o1").await.is_empty(),
        "never replayed by itself"
    );
    assert!(claim_retry(&first.pool, "o1").await.unwrap());
    route.tick().await.unwrap();
    route.tick().await.unwrap();
    assert!(
        !claim_retry(&first.pool, "o1").await.unwrap(),
        "a second press retries nothing"
    );
    route.tick().await.unwrap();
    assert_eq!(
        resumes_of(&first.pool, "o1").await,
        vec!["o1:resume:0".to_owned()]
    );

    // The press first: before the outcome is known it claims nothing; once uncertain, the press
    // and the route's step race and still one resume runs.
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o2", "deploy it"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    assert!(
        !claim_retry(&rig.pool, "o2").await.unwrap(),
        "nothing uncertain yet"
    );
    settle(&route, &rig.host, "o2", uncertain()).await;
    assert!(claim_retry(&rig.pool, "o2").await.unwrap());
    let (again, stepped) = tokio::join!(claim_retry(&rig.pool, "o2"), route.tick());
    stepped.unwrap();
    assert!(!again.unwrap());
    route.tick().await.unwrap();
    assert_eq!(
        resumes_of(&rig.pool, "o2").await,
        vec!["o2:resume:0".to_owned()]
    );
}

/// Send now (C3-1): a message waiting in the queue joins the running turn as itself, the same
/// request id and no copy, and nobody but its sender or the owner may do that.
#[tokio::test]
async fn send_now_joins_the_queued_message_itself_to_the_running_turn() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    let queued = route
        .submit(owner_says("o2", "also run the linter"))
        .await
        .unwrap();
    assert_eq!(queued.state, MessageState::Accepted);

    let refused = route
        .steer_queued("o2", &SenderIn::Person(MEMBER.to_owned()))
        .await
        .unwrap_err();
    assert_eq!(
        state_of(&route, "o2").await,
        MessageState::Accepted,
        "{refused:?}"
    );

    let sent = route
        .steer_queued("o2", &SenderIn::Person(OWNER.to_owned()))
        .await
        .unwrap();
    assert_eq!(
        (sent.request_id.as_str(), sent.joined.as_deref()),
        ("o2", Some("o1"))
    );
    assert_eq!(sent.state, MessageState::Typed);
    assert!(
        rig.host.state().interrupts.is_empty(),
        "send now never interrupts"
    );
    assert_eq!(handed_ids(&rig.host), vec!["o1".to_owned()]);
    let typed = rig.host.state().steered[0].2.clone();
    assert!(
        typed.contains("request: o2") && typed.contains("also run the linter"),
        "{typed}"
    );
}

/// A turn that ended before the agent took the steer keeps its own answer; the steered message
/// is the next turn.
#[tokio::test]
async fn a_steer_the_finished_turn_never_took_is_answered_as_its_own_turn() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    route.steer(owner_says("o2", "and lint")).await.unwrap();

    rig.host.set_result("o1", finished("work done"));
    route.tick().await.unwrap();

    assert_eq!(state_of(&route, "o1").await, MessageState::Finished);
    assert_eq!(state_of(&route, "o2").await, MessageState::Typed);
    rig.host.set_result("o2", finished("lint clean"));
    route.tick().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), route.wake.notified())
        .await
        .expect("the result task wakes the route");
    route.tick().await.unwrap();
    assert_eq!(
        route.message("o2").await.unwrap().unwrap().reply.as_deref(),
        Some("lint clean")
    );
    assert_eq!(
        route.message("o1").await.unwrap().unwrap().reply.as_deref(),
        Some("work done")
    );
}

/// C1-02: a steer is held to its sender's limits like any message: under a used-up limit it is
/// refused with the reason and nothing reaches the pane.
#[tokio::test]
async fn a_steer_is_refused_by_a_used_up_limit() {
    use super::super::usage_limits::use_up_today;
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "do the work")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    use_up_today(&rig.pool).await;

    route.steer(owner_says("o2", "and this too")).await.unwrap();

    assert_eq!(state_of(&route, "o2").await, MessageState::Failed);
    assert_eq!(handed_ids(&rig.host), vec!["o1".to_owned()]);
    assert!(rig.host.state().interrupts.is_empty());
}

/// C1-13: every turn the pane took counts against the limits, whatever its end; its tokens are
/// unknown, never zero. C1-03: a failure naming a used-up quota fences the agent, as on
/// origin/main.
#[tokio::test]
async fn failed_and_stopped_turns_are_counted_and_a_quota_failure_fences_the_agent() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "first")).await.unwrap();
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o1",
        TurnOutcome::Failed {
            code: "AGENT_FAILED".to_owned(),
            message: "429 quota exceeded".to_owned(),
        },
    )
    .await;
    route.submit(owner_says("o2", "second")).await.unwrap();
    route.tick().await.unwrap();
    let session = route.message("o2").await.unwrap().unwrap().session;
    if state_of(&route, "o2").await == MessageState::Typed {
        route
            .stop(&session, &SenderIn::Person(OWNER.to_owned()))
            .await
            .unwrap();
    }

    let counted: Vec<(String, Option<i64>)> =
        sqlx::query_as("SELECT run_id, tokens FROM supervisor_run_usage ORDER BY run_id")
            .fetch_all(&rig.pool)
            .await
            .unwrap();
    assert!(counted.contains(&("o1".to_owned(), None)), "{counted:?}");
    let agent = rig.sessions.load(&session).await.unwrap().current.agent;
    let fenced =
        !crate::spend_guard::guard_request(&rig.pool, &crate::spend_guard::harness_session(&agent))
            .await
            .allow();
    assert!(fenced, "a used-up quota fences {agent}");
    if state_of(&route, "o2").await == MessageState::Cancelled {
        assert!(counted.contains(&("o2".to_owned(), None)), "{counted:?}");
    }
}

/// C1-08: a turn whose pane shows no progress for the deadline is ended, its person told why,
/// and the pane restarted; a pane that keeps changing is never cut by time alone.
#[tokio::test]
async fn a_turn_without_progress_past_its_deadline_is_ended_and_its_pane_restarted() {
    use crate::supervisor::pane_host::tests::FakeHost as Host;
    use crate::supervisor::pane_host::PaneActivity;
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.set_turn_deadline(Duration::ZERO);
    let mut events = route.subscribe();
    route.submit(owner_says("o1", "long work")).await.unwrap();
    route.tick().await.unwrap();
    let session = route.message("o1").await.unwrap().unwrap().session;
    let pane = rig.sessions.load(&session).await.unwrap().pane.unwrap();

    // Changing readings are progress: the turn runs on.
    for conversation in ["c1", "c2", "c3"] {
        let mut reading = Host::live_reading(Some(conversation));
        reading.activity = PaneActivity::Working;
        rig.host.set_reading(&pane, Some(reading));
        route.tick().await.unwrap();
        assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    }
    // The same reading twice past a zero deadline is a stall.
    route.tick().await.unwrap();

    assert_eq!(state_of(&route, "o1").await, MessageState::Uncertain);
    assert!(rig
        .host
        .state()
        .interrupts
        .iter()
        .any(|(_, request)| request == "o1"));
    route.tick().await.unwrap();
    let told = delivered(&mut events).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(!told[0].reply.is_empty());
}

/// C1-07/C3-15: a settled reply is delivered once, with how long its turn ran.
#[tokio::test]
async fn a_reply_is_delivered_once_with_its_turn_time() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let mut events = route.subscribe();
    route.submit(owner_says("o1", "hello")).await.unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", finished("hi")).await;
    route.tick().await.unwrap();
    route.tick().await.unwrap();
    let once = delivered(&mut events).await;
    assert_eq!(once.len(), 1, "{once:?}");
    assert!(once[0].turn_ms.is_some());
    let posted: String =
        sqlx::query_scalar("SELECT post_state FROM supervisor_messages WHERE request_id = 'o1'")
            .fetch_one(&rig.pool)
            .await
            .unwrap();
    assert_ne!(posted, "pending");
}

/// C2-3: a messenger chat a turn comes from is bound to the owner's supervisor once, so the work
/// ordered there reports back to that chat and thread (rule R-2, Decision O).
#[tokio::test]
async fn a_messenger_thread_is_bound_once_for_the_work_ordered_there() {
    let rig = rig(true).await;
    let key = SessionKey::new("slack", Some("T1"), "C1", Some("1.1"), "");
    let first = bind_origin(&rig.pool, ChannelProvider::messenger("slack"), &key)
        .await
        .expect("the thread is bound");
    let again = bind_origin(&rig.pool, ChannelProvider::messenger("slack"), &key).await;
    assert_eq!(again.as_deref(), Some(first.as_str()));
    let (channel, thread): (String, String) = sqlx::query_as(
        "SELECT channel_id, thread_id FROM supervisor_channel_bindings WHERE binding_id = ?",
    )
    .bind(&first)
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!((channel.as_str(), thread.as_str()), ("C1", "1.1"));
    assert_eq!(
        bind_origin(&rig.pool, ChannelProvider::DESKTOP, &key).await,
        None
    );
}

/// R2A-5: the binding Slack's routing already made for the owner's thread (with the bot's account
/// and the team, which a message's key does not carry) is the one a pane turn uses, so the project
/// scope the owner gave it holds; no second, unscoped binding is made.
#[tokio::test]
async fn a_slack_threads_own_binding_is_found_whatever_account_made_it() {
    let rig = rig(true).await;
    let owner = crate::chat::owner_turn::owner_principal(&rig.pool)
        .await
        .expect("an owner");
    let identity = crate::supervisor::identity_of(&rig.pool, &owner)
        .await
        .unwrap()
        .expect("the owner's supervisor");
    let address = crate::supervisor::ChannelAddress {
        provider: ChannelProvider::messenger("slack"),
        workspace_id: "T1".to_owned(),
        account_id: "UBOT".to_owned(),
        channel_id: "C1".to_owned(),
        thread_id: "1.1".to_owned(),
        owner_principal: owner,
    };
    let routed =
        crate::supervisor::bind_channel(&rig.pool, &identity.supervisor_id, &address, None, None)
            .await
            .unwrap();
    let key = SessionKey::new("slack", None::<String>, "C1", Some("1.1"), "");
    assert_eq!(
        bind_origin(&rig.pool, ChannelProvider::messenger("slack"), &key)
            .await
            .as_deref(),
        Some(routed.binding_id.as_str())
    );
    let bindings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_channel_bindings")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert_eq!(bindings, 1);
}

/// Decision 10 (corrected): a messenger turn that definitely failed climbs origin/main's resume
/// ladder: its person is told the reason and that it is tried again, and once due it is sent
/// again from the same sender in the same place.
#[tokio::test]
async fn a_failed_messenger_turn_is_told_and_resumed_on_the_ladder() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "build it"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o1",
        TurnOutcome::Failed {
            code: "AGENT_FAILED".to_owned(),
            message: "upstream 500".to_owned(),
        },
    )
    .await;
    let (state, next_at): (String, Option<String>) =
        sqlx::query_as("SELECT state, next_at FROM owner_turn_attempts WHERE owner_turn = 'o1'")
            .fetch_one(&rig.pool)
            .await
            .unwrap();
    assert_eq!(state, "pending");
    assert!(next_at.is_some());
    let told = outbox(&rig.pool).await;
    assert!(
        told.iter().any(|(_, text)| text.contains("upstream 500")),
        "{told:?}"
    );

    sqlx::query(
        "UPDATE owner_turn_attempts SET next_at = '2000-01-01T00:00:00Z' WHERE owner_turn = 'o1'",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    route.tick().await.unwrap();
    let resumed = route
        .message("o1:resume:1")
        .await
        .unwrap()
        .expect("the resume is queued");
    assert!(resumed.text.contains(resume::RESUME_MARKER));
    assert_eq!(resumed.origin, in_thread("1.1"));
}

/// What the messenger side was handed to re-measure: the conversation and the raw reply.
static MEASURED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// The upper layers as the supervisor sees them, recording each reply handed on for its claims.
struct MeasuringPorts;

#[async_trait::async_trait]
impl crate::ports::SupervisorPorts for MeasuringPorts {
    async fn cron_publish_hold(
        &self,
        _: &SqlitePool,
        _: &str,
    ) -> crate::error::Result<Option<String>> {
        Ok(None)
    }

    async fn measure_reply_claims(&self, _: &SqlitePool, session: &SessionKey, reply: &str) {
        MEASURED
            .lock()
            .unwrap()
            .push((session.storage_key(), reply.to_owned()));
    }
}

/// C3-8: the raw reply of a chat turn goes to the messenger side's re-measure, once per chat it
/// was queued for, while the chat itself never sees the marker.
#[tokio::test]
async fn the_report_claims_of_a_chat_reply_are_passed_on() {
    crate::ports::install(&MeasuringPorts);
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "is it up?"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    let reply = "It is up, checked at 4f2c. [[measure [\"uptime\"] expect~\"up\"]]";
    settle(&route, &rig.host, "o1", finished(reply)).await;
    let key = SessionKey::new("slack", Some("T1"), "C1", Some("1.1"), "").storage_key();
    let measured: Vec<_> = MEASURED
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, text)| text == reply)
        .cloned()
        .collect();
    assert_eq!(measured, vec![(key, reply.to_owned())]);
    let posted = outbox(&rig.pool).await;
    assert!(
        posted.iter().all(|(_, text)| !text.contains("[[measure")),
        "{posted:?}"
    );
}

/// A channel or person session is created with the name its messenger shows, and keeps it; a
/// message without one names it by messenger and id, never by the stored address.
#[tokio::test]
async fn channel_and_person_sessions_are_titled_by_the_names_their_messenger_shows() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let title_of = |accepted: Accepted| {
        let sessions = Arc::clone(&rig.sessions);
        async move { sessions.load(&accepted.session).await.unwrap().title }
    };
    let named = Submission {
        title: Some("#general".to_owned()),
        ..member_in("C1", "c1", MEMBER)
    };
    assert_eq!(
        title_of(route.submit(named).await.unwrap()).await,
        "#general"
    );
    let later = Submission {
        title: Some("#renamed".to_owned()),
        ..member_in("C1", "c2", MEMBER)
    };
    assert_eq!(
        title_of(route.submit(later).await.unwrap()).await,
        "#general"
    );
    let person = Submission {
        title: Some("Alice".to_owned()),
        ..from(
            SenderIn::Person(MEMBER.to_owned()),
            "p1",
            "hi",
            app(Place::Private),
        )
    };
    assert_eq!(title_of(route.submit(person).await.unwrap()).await, "Alice");
    // Without a name it is titled from its address, which intake writes as a session storage
    // key (`channel_address`), never shown raw.
    let mut unnamed = member_in("C2", "c3", MEMBER);
    unnamed.origin.place = Place::Channel {
        address: SessionKey::new("slack", Some("T1"), "C2", None::<String>, "").storage_key(),
    };
    let title = title_of(route.submit(unnamed).await.unwrap()).await;
    assert_eq!(title, "Slack #C2");
}

/// S2-05: a channel session made before its name was known (a lookup failed, an older intake)
/// takes the readable name from the first message that carries it, so its pane launches under
/// that name, the one the daemon lists; a name it already has stays.
#[tokio::test]
async fn a_channel_named_by_its_id_takes_its_real_name_when_a_message_brings_it() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let address = SessionKey::new("slack", Some("T1"), "C3", None::<String>, "").storage_key();
    let in_c3 = |request_id: &str, title: Option<&str>| {
        let mut submission = member_in("C3", request_id, MEMBER);
        submission.origin.place = Place::Channel {
            address: address.clone(),
        };
        submission.title = title.map(str::to_owned);
        submission
    };
    let first = route.submit(in_c3("n1", None)).await.unwrap();
    assert_eq!(
        rig.sessions.load(&first.session).await.unwrap().title,
        "Slack #C3"
    );

    let named = route.submit(in_c3("n2", Some("#design"))).await.unwrap();
    assert_eq!(named.session, first.session);
    assert_eq!(
        rig.sessions.load(&first.session).await.unwrap().title,
        "#design"
    );

    route.submit(in_c3("n3", Some("#renamed"))).await.unwrap();
    assert_eq!(
        rig.sessions.load(&first.session).await.unwrap().title,
        "#design"
    );
}

#[test]
fn a_channel_session_is_titled_by_its_messenger_and_channel() {
    let channel = SessionKey::new("slack", Some("T1"), "C1", None::<String>, "").storage_key();
    assert_eq!(channel_title(&channel), "Slack #C1");
    let thread = SessionKey::new("slack", Some("T1"), "C1", Some("1.1"), "").storage_key();
    assert_eq!(channel_title(&thread), "Slack #C1 (1.1)");
    assert_eq!(channel_title("not a key"), "not a key");
}

#[test]
fn every_turn_starts_with_the_owner_s_clock() {
    let line = owner_clock_line(chrono::Utc::now());
    assert!(line.starts_with("[Owner local time: "), "{line}");
}

/// Stop ends the resumes still to come of the session's failed messages (decision 10).
#[tokio::test]
async fn stop_ends_the_resumes_still_to_come() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "hello")).await.unwrap();
    let session = route.message("o1").await.unwrap().unwrap().session;
    sqlx::query(
        "INSERT INTO owner_turn_attempts(owner_turn, session_key, attempt, failure, next_at, state)
         VALUES('o1', ?, 1, 'x', '2999-01-01T00:00:00Z', 'pending')",
    )
    .bind(&session)
    .execute(&rig.pool)
    .await
    .unwrap();

    route
        .stop(&session, &SenderIn::Person(OWNER.to_owned()))
        .await
        .unwrap();

    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM owner_turn_attempts")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// Words someone else wrote are no order, whoever sent them (decision 5): a quoted owner message
/// runs as a turn that reads and reports only, and no later message joins it.
#[tokio::test]
async fn a_quoted_message_of_the_owner_is_never_joined() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit_quoted(owner_says("o1", "forwarded: stop everything"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);

    let next = route
        .steer(owner_says("o2", "what is this?"))
        .await
        .unwrap();

    assert_eq!(next.joined, None);
    assert_eq!(next.state, MessageState::Accepted);
    assert!(rig.host.state().steered.is_empty());
}

/// What the agent last reported, as the fleet shows it.
struct Reports(std::sync::Mutex<(String, i64)>);

#[async_trait::async_trait]
impl FleetSource for Reports {
    async fn list(
        &self,
    ) -> Result<Vec<crate::supervisor::panel_contract::FleetSession>, crate::error::HubError> {
        let (pane, at) = self.0.lock().unwrap().clone();
        let listed = serde_json::json!({
            "sessionRef": format!("local:{pane}"),
            "hostId": "local",
            "hostLabel": "local",
            "title": "Supervisor",
            "cwd": "/tmp",
            "agent": "maho",
            "state": "working",
            "stateSource": "provider",
            "stateSinceMs": null,
            "screenChangedAtMs": null,
            "agentReportedAtMs": at,
            "pendingPrompt": null,
            "lastAssistantLine": null,
            "updatedAtMs": 0,
            "stale": false,
            "branch": null,
        });
        Ok(vec![serde_json::from_value(listed).expect("fleet row")])
    }
}

/// Long work whose agent keeps reporting is never cut, although its pane reads the same.
#[tokio::test]
async fn a_turn_whose_agent_keeps_reporting_is_not_cut() {
    let rig = rig(true).await;
    let reports = Arc::new(Reports(std::sync::Mutex::new((String::new(), 0))));
    let route = Messages::new(
        rig.pool.clone(),
        Arc::clone(&rig.sessions),
        Some(Arc::clone(&reports) as Arc<dyn FleetSource>),
        SessionDefaults {
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            choice: SessionChoice::agent(super::super::pane_session::DEFAULT_AGENT),
        },
    );
    route.set_turn_deadline(Duration::ZERO);
    route.submit(owner_says("o1", "long work")).await.unwrap();
    route.tick().await.unwrap();
    let session = route.message("o1").await.unwrap().unwrap().session;
    let pane = rig.sessions.load(&session).await.unwrap().pane.unwrap();

    for at in 1..4 {
        *reports.0.lock().unwrap() = (pane.clone(), at);
        route.tick().await.unwrap();
        assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    }
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Uncertain);
}

async fn make_due(pool: &SqlitePool) {
    sqlx::query(
        "UPDATE owner_turn_attempts SET next_at = '2000-01-01T00:00:00Z' WHERE state = 'pending'",
    )
    .execute(pool)
    .await
    .unwrap();
}

fn broke() -> TurnOutcome {
    TurnOutcome::Failed {
        code: "AGENT_FAILED".to_owned(),
        message: "upstream 500".to_owned(),
    }
}

/// A resume repeats the whole order: what was steered into the failed turn (the correction), and
/// the files its text names. A stop between the submit and the ladder's write adds no second one.
#[tokio::test]
async fn a_resume_carries_the_steered_corrections_and_is_released_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "build /tmp/shot.png"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    let steer = route
        .steer(in_thread_from(OWNER, "o2", "but do not push"))
        .await
        .unwrap();
    assert_eq!(steer.joined.as_deref(), Some("o1"));
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o2", broke()).await;

    make_due(&rig.pool).await;
    route.tick().await.unwrap();
    let resumed = route
        .message("o1:resume:1")
        .await
        .unwrap()
        .expect("a resume");
    let order = resumed
        .text
        .find("build /tmp/shot.png")
        .expect("the order and its file");
    let correction = resumed
        .text
        .find("but do not push")
        .expect("the correction");
    assert!(order < correction);

    sqlx::query("UPDATE owner_turn_attempts SET next_at = '2000-01-01T00:00:00Z'")
        .execute(&rig.pool)
        .await
        .unwrap();
    route.tick().await.unwrap();
    let resumes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_messages WHERE request_id LIKE 'o1:resume:%'",
    )
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(resumes, 1);
}

#[tokio::test]
async fn a_resume_that_can_never_be_submitted_is_given_up_and_the_others_still_run() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    for id in ["o1", "o3"] {
        route
            .submit(in_thread_from(OWNER, id, "build it"))
            .await
            .unwrap();
        route.tick().await.unwrap();
        settle(&route, &rig.host, id, broke()).await;
    }
    // Its resume's id is taken by another message, so submitting it always conflicts.
    route
        .submit(in_thread_from(OWNER, "o1:resume:1", "something else"))
        .await
        .unwrap();

    make_due(&rig.pool).await;
    route.tick().await.unwrap();

    assert!(route.message("o3:resume:1").await.unwrap().is_some());
    let state: String =
        sqlx::query_scalar("SELECT state FROM owner_turn_attempts WHERE owner_turn = 'o1'")
            .fetch_one(&rig.pool)
            .await
            .unwrap();
    assert_eq!(state, "exhausted");
    let told = outbox(&rig.pool).await;
    assert!(
        told.iter()
            .any(|(_, text)| text.contains("something") || text.contains("o1:resume:1")),
        "{told:?}"
    );
}

/// S-1: when `supervisor_identity` has 0 or 2+ rows, an internal verdict ask does not hang
/// silently: `hand()` notes why the message waits, `PaneAsker::state_on` returns `Err` so the
/// goal is held `awaiting_owner`, and once a single owner exists again the message is handed over.
#[tokio::test]
async fn missing_or_ambiguous_owner_notes_wait_and_holds_verdict_ask() {
    use crate::supervisor::goal_verdict::{AskState, PaneAsker};

    let rig = rig(true).await;
    let route = route_of(&rig);
    // Remove the installation owner so `installation_owner` returns Unauthorized.
    sqlx::query("DELETE FROM supervisor_identity")
        .execute(&rig.pool)
        .await
        .unwrap();

    // Before submission, `PaneAsker::state_on` fails with the owner error instead of returning None.
    let err = PaneAsker::state_on(&route, "goal-verdict:g1:a1:r1")
        .await
        .unwrap_err();
    assert!(err.contains("supervisor identity"), "{err}");

    // Submitting an internal ask and ticking records the wait reason on the row without handing it over.
    route
        .submit(event("goal-verdict:g1:a1:r1", Some("g1"), "judge g1"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    let pending = route
        .message("goal-verdict:g1:a1:r1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.state, MessageState::Accepted);
    assert!(
        pending
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("supervisor identity")),
        "{pending:?}"
    );
    assert!(handed_ids(&rig.host).is_empty());
    assert!(PaneAsker::state_on(&route, "goal-verdict:g1:a1:r1")
        .await
        .is_err());

    // Two identities are also refused.
    crate::supervisor::ensure_identity(&rig.pool, OWNER)
        .await
        .unwrap();
    crate::supervisor::ensure_identity(&rig.pool, MEMBER)
        .await
        .unwrap();
    assert!(PaneAsker::state_on(&route, "goal-verdict:g1:a1:r1")
        .await
        .is_err());

    // Once a single owner exists again, `PaneAsker::state_on` reports Running and `tick()` hands it over.
    sqlx::query("DELETE FROM supervisor_identity WHERE owner_principal = ?")
        .bind(MEMBER)
        .execute(&rig.pool)
        .await
        .unwrap();
    assert_eq!(
        PaneAsker::state_on(&route, "goal-verdict:g1:a1:r1")
            .await
            .unwrap(),
        Some(AskState::Running)
    );
    route.tick().await.unwrap();
    assert_eq!(handed_ids(&rig.host), ["goal-verdict:g1:a1:r1"]);
}

/// A verdict ask waiting in a supervisor session the owner stopped returns `Err` from
/// `PaneAsker::state_on` so the goal is held instead of hanging in `verifying`.
#[tokio::test]
async fn stopped_supervisor_session_holds_verdict_ask() {
    use crate::supervisor::goal_verdict::PaneAsker;

    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(event("goal-verdict:g2:a1:r1", Some("g2"), "judge g2"))
        .await
        .unwrap();
    sqlx::query("UPDATE supervisor_pane_sessions SET state = ? WHERE session = ?")
        .bind("stopped")
        .bind(DEFAULT_SESSION)
        .execute(&rig.pool)
        .await
        .unwrap();

    let err = PaneAsker::state_on(&route, "goal-verdict:g2:a1:r1")
        .await
        .unwrap_err();
    assert!(err.contains("stopped"), "{err}");
}
