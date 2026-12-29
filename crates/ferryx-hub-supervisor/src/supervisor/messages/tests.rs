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

#[tokio::test]
async fn an_internal_message_is_never_posted() {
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
            "silence without an owner decision"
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
