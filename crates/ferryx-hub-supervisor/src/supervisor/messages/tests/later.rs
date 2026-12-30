//! The answer of a turn the agent started itself reaches the conversation its message came from,
//! once (sps-fix3-answers: "run sleep 40 then tell me DONE" ended with NO_REPLY, and the DONE the
//! agent said when the sleep ended stayed in the pane on the old route).

use super::*;
use crate::supervisor::pane_host::LaterAnswer;

fn owner_dm_origin() -> Origin {
    Origin {
        surface: ChannelProvider::messenger("slack"),
        place: Place::Private,
        reply: Reply::Messenger {
            session: owner_dm(),
        },
    }
}

/// `text`, said by the agent a second from now in a turn of its own, for `request_id`.
fn later(answer_id: &str, text: &str, request_id: Option<&str>, outside: bool) -> LaterAnswer {
    LaterAnswer {
        answer_id: answer_id.to_owned(),
        text: text.to_owned(),
        at_ms: u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap() + 1000,
        request_id: request_id.map(str::to_owned),
        outside,
    }
}

async fn outbox(rig: &Rig) -> Vec<String> {
    sqlx::query_scalar("SELECT text FROM chat_outbox ORDER BY id")
        .fetch_all(&rig.pool)
        .await
        .unwrap()
}

/// Runs `request_id` to `outcome`, then lets the daemon name `answers` for its conversation and
/// asks for them twice, as two ticks (or a restart) would.
async fn ran_then_said(
    rig: &Rig,
    route: &Messages,
    submission: Submission,
    outcome: TurnOutcome,
    answers: Vec<LaterAnswer>,
) {
    let request_id = submission.request_id.clone();
    route.submit(submission).await.unwrap();
    route.tick().await.unwrap();
    settle(route, &rig.host, &request_id, outcome).await;
    rig.host.state().later.insert(request_id.clone(), answers);
    let row = route.row(&request_id).await.unwrap().unwrap();
    route.deliver_later_of(&row).await.unwrap();
    route.deliver_later_of(&row).await.unwrap();
}

#[tokio::test]
async fn a_reply_the_agent_said_on_its_own_reaches_the_owner_s_dm_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let dm = from(
        SenderIn::Person(OWNER.to_owned()),
        "o1",
        "run sleep 40 then tell me DONE",
        owner_dm_origin(),
    );
    ran_then_said(
        &rig,
        &route,
        dm,
        finished("NO_REPLY"),
        vec![
            later("c1:1", "NO_REPLY", Some("o1"), true),
            later("c1:2", "DONE", Some("o1"), true),
        ],
    )
    .await;

    let posted = outbox(&rig).await;
    assert_eq!(
        posted.iter().filter(|text| text.contains("DONE")).count(),
        1,
        "DONE once: {posted:?}"
    );
    assert!(
        !posted.iter().any(|text| text.contains("NO_REPLY")),
        "NO_REPLY posts nothing: {posted:?}"
    );
    let stored = route.message("agent-turn:c1:2").await.unwrap().unwrap();
    assert_eq!(stored.state, MessageState::Finished);
    assert_eq!(stored.reply.as_deref(), Some("DONE"));
}

#[tokio::test]
async fn a_reply_the_agent_said_on_its_own_is_delivered_to_the_app_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let mut events = route.subscribe();
    ran_then_said(
        &rig,
        &route,
        owner_says("a1", "run sleep 40 then tell me DONE"),
        finished("NO_REPLY"),
        vec![later("c1:2", "DONE", None, true)],
    )
    .await;

    let mut delivered = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let MessageEvent::Delivered(delivery) = event {
            if delivery.request_id != "a1" {
                delivered.push((delivery.request_id, delivery.reply));
            }
        }
    }
    assert_eq!(
        delivered,
        [("agent-turn:c1:2".to_owned(), "DONE".to_owned())]
    );
}

#[tokio::test]
async fn a_turn_someone_may_have_typed_himself_is_never_posted_outside_the_owner_s_app() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let dm = from(
        SenderIn::Person(OWNER.to_owned()),
        "o1",
        "run sleep 40",
        owner_dm_origin(),
    );
    ran_then_said(
        &rig,
        &route,
        dm,
        finished("started"),
        vec![later("c1:2", "DONE", Some("o1"), false)],
    )
    .await;
    assert!(outbox(&rig).await.iter().all(|text| !text.contains("DONE")));
    let shown: Vec<String> = sqlx::query_scalar(
        "SELECT text FROM supervisor_app_transcript WHERE request_id = 'agent-turn:c1:2'",
    )
    .fetch_all(&rig.pool)
    .await
    .unwrap();
    assert_eq!(shown, ["DONE"], "shown once in the owner's app");

    // In a shared channel's session it is not shown anywhere.
    let member = from(
        SenderIn::Person(MEMBER.to_owned()),
        "m1",
        "run sleep 40",
        in_thread("1.1"),
    );
    ran_then_said(
        &rig,
        &route,
        member,
        finished("started"),
        vec![later("c2:2", "DONE", Some("m1"), false)],
    )
    .await;
    assert!(route.message("agent-turn:c2:2").await.unwrap().is_none());
}

#[tokio::test]
async fn nothing_is_delivered_from_a_stopped_turn() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let dm = from(
        SenderIn::Person(OWNER.to_owned()),
        "o1",
        "run sleep 40 then tell me DONE",
        owner_dm_origin(),
    );
    ran_then_said(
        &rig,
        &route,
        dm,
        TurnOutcome::Stopped,
        vec![later("c1:2", "DONE", Some("o1"), true)],
    )
    .await;
    assert!(outbox(&rig).await.iter().all(|text| !text.contains("DONE")));
    assert!(route.message("agent-turn:c1:2").await.unwrap().is_none());
}

/// What the daemon reports for "run sleep 40 then tell me DONE" when the work ends within the
/// wait: the earlier text, then the answer, in one result; nothing is left to say later.
const IN_ORDER: &str = "sleep 40 runs; I will tell you when it ends\n\nDONE";

fn in_written_order(text: &str) -> bool {
    matches!(
        (text.find("I will tell you"), text.find("DONE")),
        (Some(promise), Some(done)) if promise < done
    )
}

#[tokio::test]
async fn a_message_s_texts_reach_the_dm_once_in_the_order_they_were_written() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let dm = from(
        SenderIn::Person(OWNER.to_owned()),
        "o1",
        "run sleep 40 then tell me DONE",
        owner_dm_origin(),
    );
    ran_then_said(&rig, &route, dm, finished(IN_ORDER), Vec::new()).await;
    let posted = outbox(&rig).await;
    let done: Vec<&String> = posted.iter().filter(|text| text.contains("DONE")).collect();
    assert_eq!(done.len(), 1, "one post: {posted:?}");
    assert!(
        in_written_order(done[0]),
        "promise before the result: {posted:?}"
    );
    assert!(
        posted
            .iter()
            .all(|text| !text.contains("I will tell you") || text.contains("DONE")),
        "the earlier text is not posted again on its own: {posted:?}"
    );

    // A restart between the settle and the post: the reply queued with the settle goes out
    // once, and the new process finds nothing else to say.
    let restarted = route_of(&rig);
    restarted.tick().await.unwrap();
    let row = restarted.row("o1").await.unwrap().unwrap();
    restarted.deliver_later_of(&row).await.unwrap();
    assert_eq!(
        outbox(&rig).await,
        posted,
        "nothing posted twice after a restart"
    );
}

#[tokio::test]
async fn a_message_s_texts_reach_the_app_once_in_the_order_they_were_written() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let mut events = route.subscribe();
    ran_then_said(
        &rig,
        &route,
        owner_says("a1", "run sleep 40 then tell me DONE"),
        finished(IN_ORDER),
        Vec::new(),
    )
    .await;
    // A message with one text is delivered as it was written.
    ran_then_said(
        &rig,
        &route,
        owner_says("a2", "ping"),
        finished("pong"),
        Vec::new(),
    )
    .await;
    let mut delivered = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let MessageEvent::Delivered(delivery) = event {
            delivered.push((delivery.request_id, delivery.reply));
        }
    }
    assert_eq!(
        delivered,
        [
            ("a1".to_owned(), IN_ORDER.to_owned()),
            ("a2".to_owned(), "pong".to_owned())
        ],
        "one reply each, the promise before the result"
    );
}
