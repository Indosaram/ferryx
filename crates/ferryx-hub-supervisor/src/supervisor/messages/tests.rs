use super::*;
use crate::supervisor::pane_host::tests::FakeHost;
use crate::supervisor::pane_host::{Handover, AGENT_UNSUPPORTED};
use crate::supervisor::pane_session::tests::{rig, Rig, MEMBER, OWNER};
use crate::supervisor::pane_session::SessionState;
use crate::supervisor::ChannelProvider;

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
    host.set_result(request_id, outcome);
    tokio::time::timeout(Duration::from_secs(10), route.wake.notified())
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
    assert_eq!(handed_ids(&rig.host), vec!["o1".to_owned(), "e1".to_owned()]);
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

    let stopped = route
        .stop(&owner_session, &SenderIn::Person(OWNER.to_owned()))
        .await
        .unwrap();
    assert_eq!(stopped.as_deref(), Some("o1"));
    assert_eq!(state_of(&route, "o1").await, MessageState::Cancelled);
    assert_eq!(state_of(&route, "m1").await, MessageState::Typed, "another session's turn runs on");
    let owner_pane = rig.sessions.load(&owner_session).await.unwrap().pane.unwrap();
    assert_eq!(rig.host.state().interrupts, vec![(owner_pane, "o1".to_owned())]);

    // The member stops the turn he asked for; nothing runs in the owner's session any more.
    let own = route
        .stop(&channel_session, &SenderIn::Person(MEMBER.to_owned()))
        .await
        .unwrap();
    assert_eq!(own.as_deref(), Some("m1"));
    assert_eq!(route.stop(&owner_session, &SenderIn::Person(OWNER.to_owned())).await.unwrap(), None);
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
        .replace("m1", &stranger, from(stranger.clone(), "m2", "mine", channel()))
        .await;
    assert_eq!(refused.unwrap_err().code, STOP_NOT_ALLOWED);
    assert_eq!(state_of(&route, "m1").await, MessageState::Accepted);
    assert!(route.message("m2").await.unwrap().is_none());

    let edited = route
        .replace("m1", &member(), from(member(), "m2", "please look twice", channel()))
        .await
        .unwrap();
    assert!(!edited.repeated);
    assert_eq!(state_of(&route, "m1").await, MessageState::Cancelled);
    assert_eq!(state_of(&route, "m2").await, MessageState::Accepted);

    let again = route
        .replace("m1", &member(), from(member(), "m2", "please look twice", channel()))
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

    assert!(route.fail_waiting("m1", "its files stayed behind").await.unwrap());
    let failed = route.message("m1").await.unwrap().unwrap();
    assert_eq!(failed.state, MessageState::Failed);
    assert_eq!(failed.detail.as_deref(), Some("its files stayed behind"));
    assert!(route.waiting().await.unwrap().is_empty());
    assert!(!route.fail_waiting("m1", "again").await.unwrap(), "a settled message is left as it is");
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
    assert_eq!(
        route.park_idle(Duration::ZERO).await.unwrap(),
        vec![session.clone()]
    );
    let parked = rig.sessions.load(&session).await.unwrap();
    assert_eq!(parked.state, SessionState::Idle);
    assert!(parked.pane.is_none());
    assert_eq!(parked.conversation, conversation);
    assert!(!route.park(&session).await.unwrap(), "nothing left to close");

    // Its next message brings it back.
    route.submit(person("m2")).await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(handed_ids(&rig.host), vec!["m1".to_owned(), "m2".to_owned()]);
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
    assert_eq!(handed_ids(&rig.host), vec!["m1".to_owned(), "m2".to_owned()]);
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

/// Records that the message `request_id` of `session` ordered `goal` for `principal`.
async fn ordered(rig: &Rig, goal: &str, session: &str, request_id: &str, principal: &str) {
    sqlx::query(
        "INSERT INTO supervisor_pane_work (goal_id, session, request_id, requester_kind, requester)
         VALUES (?, ?, ?, 'person', ?)",
    )
    .bind(goal)
    .bind(session)
    .bind(request_id)
    .bind(principal)
    .execute(&rig.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn work_the_owner_ordered_in_a_channel_reports_to_his_thread() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let asked = route
        .submit(from(
            SenderIn::Person(OWNER.to_owned()),
            "o1",
            "build it",
            in_thread("1.1"),
        ))
        .await
        .unwrap();
    ordered(&rig, "g1", &asked.session, "o1", OWNER).await;

    let event = route
        .submit(event("e1", Some("g1"), "the worker finished"))
        .await
        .unwrap();

    assert_eq!(event.session, asked.session);
    let stored = route.message("e1").await.unwrap().unwrap();
    assert_eq!(stored.origin, in_thread("1.1"));
}

#[tokio::test]
async fn work_the_owner_ordered_privately_stays_silent_in_his_session() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let asked = route.submit(owner_says("o1", "build it")).await.unwrap();
    ordered(&rig, "g1", &asked.session, "o1", OWNER).await;

    let event = route
        .submit(event("e1", Some("g1"), "the worker finished"))
        .await
        .unwrap();

    assert_eq!(event.session, DEFAULT_SESSION);
    let stored = route.message("e1").await.unwrap().unwrap();
    assert_eq!(stored.origin.reply, Reply::Silent);
}

#[tokio::test]
async fn channel_work_whose_order_is_gone_reports_to_the_channel_itself() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let asked = route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m1",
            "hello",
            in_thread("1.1"),
        ))
        .await
        .unwrap();
    ordered(&rig, "g1", &asked.session, "gone", MEMBER).await;

    route
        .submit(event("e1", Some("g1"), "the worker finished"))
        .await
        .unwrap();

    let stored = route.message("e1").await.unwrap().unwrap();
    let Reply::Messenger { session } = stored.origin.reply else {
        panic!("channel work is posted: {:?}", stored.origin);
    };
    assert_eq!((session.channel_id.as_str(), session.thread_id), ("C1", None));
}

#[tokio::test]
async fn orders_from_two_threads_each_report_to_their_own_thread() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let first = route
        .submit(from(
            SenderIn::Person(OWNER.to_owned()),
            "o1",
            "build a",
            in_thread("1.1"),
        ))
        .await
        .unwrap();
    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "o2",
            "build b",
            in_thread("2.2"),
        ))
        .await
        .unwrap();
    ordered(&rig, "g-o1", &first.session, "o1", OWNER).await;
    ordered(&rig, "g-o2", &first.session, "o2", MEMBER).await;
    for (request_id, goal) in [("e1", "g-o1"), ("e2", "g-o2"), ("e3", "g-o1")] {
        route
            .submit(event(request_id, Some(goal), "progress"))
            .await
            .unwrap();
    }

    let origin = |request_id: &'static str| {
        let route = &route;
        async move { route.message(request_id).await.unwrap().unwrap().origin }
    };
    assert_eq!(origin("e1").await, in_thread("1.1"));
    assert_eq!(origin("e2").await, in_thread("2.2"));
    assert_eq!(origin("e3").await, in_thread("1.1"));
    for (leader, other) in [("e1", "e2"), ("e2", "e1")] {
        let row = route.row(leader).await.unwrap().unwrap();
        let batched: Vec<String> = route
            .batch(&row)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.request_id)
            .collect();
        assert!(!batched.iter().any(|id| id == other), "{leader} batched {batched:?}");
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
    let (owner, c1, c2, c1b) = (session("o1").await, session("c1").await, session("c2").await, session("c1b").await);
    assert_ne!(c1, c2);
    assert_ne!(c1, owner);
    assert_ne!(c2, owner);
    assert_eq!(c1, c1b, "the owner's message in a channel goes to that channel's session");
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
    assert_eq!(handed_ids(&rig.host), vec!["m1".to_owned(), "m2".to_owned()]);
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

    assert_eq!(handed_ids(&rig.host), vec!["m1".to_owned()], "a member never answers the prompt");
    assert!(rig.host.state().steered.is_empty());
    assert_eq!(state_of(&route, "m2").await, MessageState::Accepted);
    assert_eq!(outbox().await, before + 1, "the channel is told once that it waits for the owner");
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
    for (key, urgent) in [(owner_dm(), true), (app_lead(), false), (channel_thread(), false)] {
        let target = key.storage_key();
        let salience = if urgent { "action" } else { "fyi" };
        for (case, outcome, topic) in [
            ("finished", finished("빌드가 끝났고 테스트 120개가 통과했습니다."), "system_turn"),
            ("blocked", finished("배포하려면 승인이 필요합니다. 승인해 주세요."), "system_turn"),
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
                    assert!(queued[0].1.contains("done_claimed"), "the events as received");
                }
            } else {
                assert!(queued.is_empty(), "{case} for {target} waits for the digest");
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
        assert!(decided[0]
            .0
            .starts_with(&format!("system_turn_unhandled:{}:", owner_dm().storage_key())));
        let queued = outbox(&rig.pool).await;
        assert_eq!(queued.len(), 1);
        assert!(queued[0].1.contains("done_claimed"));
    }
}

#[tokio::test]
async fn an_urgent_event_reaches_the_owner_dm_at_once() {
    let rig = run_events(owner_dm(), true, finished("결제 승인 요청이 왔습니다. 오늘 마감입니다.")).await;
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
    before.submit(hub_events("e1", owner_dm(), true)).await.unwrap();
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

    assert_eq!(events.session, member.session, "the owner's session never writes there");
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
    let why = may_start(&rig.pool, "").await.unwrap().expect("the limit holds");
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
    assert!(route.submit(event("e1", None, &long)).await.unwrap().repeated);
}

#[test]
fn a_known_failure_detail_is_worded_in_the_owner_s_language() {
    let text = reply_text(MessageState::Failed, None, Some(FILES_LEFT_BEHIND));
    assert!(!text.contains(FILES_LEFT_BEHIND));
}
