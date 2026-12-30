//! Q-1: a question the agent opens during a turn reaches the conversation the turn came from,
//! and a plain reply there answers it, through the real route over the fake daemon. On the old
//! route the owner's own turn never posted the question and "1" queued behind the turn that
//! waited for it, so both waited for ever.

use super::*;
use crate::supervisor::pane_prompt::OpenPrompt;
use serde_json::json;

fn question(id: &str, approval: bool) -> OpenPrompt {
    OpenPrompt {
        id: id.to_owned(),
        screen_revision: "r7".to_owned(),
        title: Some("Choice".to_owned()),
        question: "Which option do you choose between ALPHA and BETA?".to_owned(),
        options: vec!["ALPHA".to_owned(), "BETA".to_owned()],
        custom: None,
        approval,
    }
}

/// The owner's direct messages with the bot on Slack.
fn dm() -> Origin {
    Origin {
        surface: ChannelProvider::messenger("slack"),
        place: Place::Private,
        reply: Reply::Messenger {
            session: owner_dm(),
        },
    }
}

fn owner_in(origin: Origin, request_id: &str, text: &str) -> Submission {
    from(SenderIn::Person(OWNER.to_owned()), request_id, text, origin)
}

/// Opens `prompt` in the pane that runs the turn of `request_id`, as the agent does.
async fn open(rig: &Rig, route: &Messages, request_id: &str, prompt: OpenPrompt) -> String {
    let session = route.message(request_id).await.unwrap().unwrap().session;
    let pane = rig.sessions.load(&session).await.unwrap().pane.unwrap();
    let mut state = rig.host.state();
    let reading = state.panes.get_mut(&pane).unwrap();
    reading.prompt_open = true;
    reading.prompt_id = Some(prompt.id.clone());
    reading.prompt = Some(prompt);
    pane
}

fn answers(rig: &Rig) -> Vec<(String, serde_json::Value, String)> {
    rig.host
        .state()
        .prompt_answers
        .iter()
        .map(|(_, prompt, answer, request)| (prompt.clone(), answer.clone(), request.clone()))
        .collect()
}

async fn posted_to(pool: &SqlitePool, key: &SessionKey, needle: &str) -> usize {
    outbox(pool)
        .await
        .iter()
        .filter(|(to, text)| *to == key.storage_key() && text.contains(needle))
        .count()
}

#[tokio::test]
async fn a_question_in_a_slack_dm_turn_is_posted_there_and_one_answers_it() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(owner_in(dm(), "q1", "ask me to choose"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    assert_eq!(handed_ids(&rig.host), vec!["q1".to_owned()]);
    open(&rig, &route, "q1", question("p1", false)).await;

    route.tick().await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(
        posted_to(&rig.pool, &owner_dm(), "1. ALPHA").await,
        1,
        "the card is posted to the DM the turn came from, once: {:?}",
        outbox(&rig.pool).await
    );

    let accepted = route.submit(owner_in(dm(), "a1", "1")).await.unwrap();
    assert_eq!(
        answers(&rig),
        vec![("p1".to_owned(), json!({"optionIndex": 0}), "a1".to_owned())],
        "the reply answers the prompt instead of queueing"
    );
    assert_eq!(accepted.joined.as_deref(), Some("q1"));
    assert_eq!(
        handed_ids(&rig.host),
        vec!["q1".to_owned()],
        "nothing queued"
    );

    settle(&route, &rig.host, "q1", finished("You chose ALPHA, done.")).await;
    assert_eq!(state_of(&route, "q1").await, MessageState::Finished);
    assert_eq!(state_of(&route, "a1").await, MessageState::Finished);
    assert_eq!(
        posted_to(&rig.pool, &owner_dm(), "done.").await,
        1,
        "the turn's answer is posted to the DM once"
    );
}

#[tokio::test]
async fn words_that_answer_nothing_stay_a_message_and_steer_never_types_into_the_prompt() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(owner_in(dm(), "q1", "ask me to choose"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "q1", question("p1", false)).await;
    route.tick().await.unwrap();

    route
        .submit(owner_in(dm(), "w1", "what is the weather"))
        .await
        .unwrap();
    route
        .steer(owner_in(dm(), "w2", "and tomorrow?"))
        .await
        .unwrap();
    assert!(answers(&rig).is_empty());
    assert!(
        rig.host.state().steered.is_empty(),
        "nothing typed into the prompt"
    );
    assert_eq!(state_of(&route, "w1").await, MessageState::Accepted);
    assert_eq!(state_of(&route, "w2").await, MessageState::Accepted);
    assert_eq!(
        posted_to(&rig.pool, &owner_dm(), "A question is open").await
            + posted_to(&rig.pool, &owner_dm(), "질문이 열려 있습니다").await,
        2,
        "each sender is told a question is open"
    );

    let steered = route.steer(owner_in(dm(), "a1", "beta")).await.unwrap();
    assert_eq!(
        answers(&rig),
        vec![("p1".to_owned(), json!({"optionIndex": 1}), "a1".to_owned())]
    );
    assert_eq!(steered.joined.as_deref(), Some("q1"));
}

#[tokio::test]
async fn a_member_answers_an_ordinary_question_in_a_channel_and_nobody_there_an_approval() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "m1", question("p1", false)).await;
    route.tick().await.unwrap();
    let channel = SessionKey::new("slack", Some("T1"), "C1", Some("1.0"), "");
    assert_eq!(posted_to(&rig.pool, &channel, "1. ALPHA").await, 1);
    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m2",
            "2",
            in_channel("C1"),
        ))
        .await
        .unwrap();
    assert_eq!(
        answers(&rig),
        vec![("p1".to_owned(), json!({"optionIndex": 1}), "m2".to_owned())]
    );

    open(&rig, &route, "m1", question("p2", true)).await;
    route.tick().await.unwrap();
    assert_eq!(
        posted_to(&rig.pool, &channel, "1. ALPHA").await,
        1,
        "an approval for someone else shows no card in the channel"
    );
    assert_eq!(
        posted_to(&rig.pool, &channel, "waiting for the owner").await
            + posted_to(&rig.pool, &channel, "소유자의 확인을 기다리고").await,
        1,
        "the channel is told it waits for the owner"
    );
    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m3",
            "1",
            in_channel("C1"),
        ))
        .await
        .unwrap();
    assert_eq!(answers(&rig).len(), 1, "a member never gives an approval");
    assert_eq!(state_of(&route, "m3").await, MessageState::Accepted);
    route
        .submit(from(
            SenderIn::Person(OWNER.to_owned()),
            "o1",
            "1",
            in_channel("C1"),
        ))
        .await
        .unwrap();
    assert_eq!(
        answers(&rig).len(),
        1,
        "in the channel the owner gives no approval either"
    );
    assert_eq!(state_of(&route, "o1").await, MessageState::Accepted);
    route.submit(owner_says("o2", "1")).await.unwrap();
    assert_eq!(
        answers(&rig).last(),
        Some(&("p2".to_owned(), json!({"optionIndex": 0}), "o2".to_owned())),
        "the owner gives it in his own conversation"
    );
}

#[tokio::test]
async fn one_typed_in_the_app_or_on_the_phone_answers_the_open_question() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("q1", "ask me")).await.unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "q1", question("p1", false)).await;
    route.submit(owner_says("a1", "1")).await.unwrap();
    open(&rig, &route, "q1", question("p2", false)).await;
    let phone = Origin {
        surface: ChannelProvider::PHONE,
        place: Place::Private,
        reply: Reply::App {
            client: "phone-1".to_owned(),
        },
    };
    route.submit(owner_in(phone, "a2", "BETA")).await.unwrap();
    assert_eq!(
        answers(&rig),
        vec![
            ("p1".to_owned(), json!({"optionIndex": 0}), "a1".to_owned()),
            ("p2".to_owned(), json!({"optionIndex": 1}), "a2".to_owned()),
        ]
    );
}

/// A channel message held by an approval nobody there can give is told once that the owner gives
/// it elsewhere, never what it asks. The old notice told a member to answer with an option's
/// number, which it could not do.
#[tokio::test]
async fn a_message_held_by_a_question_its_sender_cannot_answer_says_who_can() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "m1", question("p1", true)).await;
    route.tick().await.unwrap();
    let channel = SessionKey::new("slack", Some("T1"), "C1", Some("1.0"), "");
    let before = outbox(&rig.pool).await.len();
    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m2",
            "what is the weather",
            in_channel("C1"),
        ))
        .await
        .unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "m2").await, MessageState::Accepted);
    assert!(answers(&rig).is_empty());
    let told: Vec<String> = outbox(&rig.pool)
        .await
        .into_iter()
        .skip(before)
        .filter(|(to, _)| *to == channel.storage_key())
        .map(|(_, text)| text)
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        !told[0].contains("ALPHA") && !told[0].contains("Which option"),
        "{told:?}"
    );
}

/// D-C: in a shared channel the owner's turn has the channel's rights like anyone's, so a
/// member answers its ordinary question and the answer joins that turn.
#[tokio::test]
async fn a_member_answers_a_question_of_the_owners_turn_in_a_channel() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(owner_in(in_channel("C1"), "o1", "ask me"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "o1", question("p1", false)).await;
    route.tick().await.unwrap();
    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m1",
            "2",
            in_channel("C1"),
        ))
        .await
        .unwrap();
    assert_eq!(
        answers(&rig),
        vec![("p1".to_owned(), json!({"optionIndex": 1}), "m1".to_owned())]
    );
    assert_eq!(
        route
            .message("m1")
            .await
            .unwrap()
            .unwrap()
            .joined
            .as_deref(),
        Some("o1")
    );
}

/// MINOR 6: the question changed before the answer reached it. The reply is not run later as an
/// order of its own; its sender is told.
#[tokio::test]
async fn an_answer_to_a_question_that_changed_is_told_and_never_run() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("q1", "ask me")).await.unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "q1", question("p1", false)).await;
    rig.host.state().prompt_changes_on_answer = true;
    route.submit(owner_says("a1", "1")).await.unwrap();
    let missed = route.message("a1").await.unwrap().unwrap();
    assert_eq!(missed.state, MessageState::Cancelled);
    assert!(missed.detail.is_some());
    route.tick().await.unwrap();
    assert_eq!(
        state_of(&route, "a1").await,
        MessageState::Cancelled,
        "never run as a turn"
    );
}

/// What the owner notice posted to the owner's conversation, which his DM and the app show.
async fn owner_cards(pool: &SqlitePool, needle: &str) -> usize {
    outbox(pool)
        .await
        .iter()
        .filter(|(to, text)| to == "desktop:owner:default" && text.contains(needle))
        .count()
}

/// The open approval cards' tags, read from what the owner was sent.
async fn card_tag(pool: &SqlitePool, title_needle: &str) -> String {
    let posted = outbox(pool).await;
    let (_, text) = posted
        .iter()
        .find(|(to, text)| to == "desktop:owner:default" && text.contains(title_needle))
        .expect("an approval card");
    let open = text.find('[').unwrap();
    let close = text[open..].find(']').unwrap() + open;
    text[open + 1..close].to_owned()
}

/// MINOR 7: an approval in a channel member's turn reaches the owner's own conversation as a
/// full card; the channel gets only the waiting line; a member's "1" is refused; the owner's
/// "1" in his own conversation answers exactly that prompt.
#[tokio::test]
async fn a_channel_approval_reaches_the_owner_and_his_answer_decides_it() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "m1", question("p1", true)).await;
    route.tick().await.unwrap();
    let channel = SessionKey::new("slack", Some("T1"), "C1", Some("1.0"), "");
    assert_eq!(
        posted_to(&rig.pool, &channel, "1. ALPHA").await,
        0,
        "no card in the channel"
    );
    assert_eq!(
        owner_cards(&rig.pool, "1. ALPHA").await,
        1,
        "the owner gets the card"
    );
    assert_eq!(
        owner_cards(&rig.pool, MEMBER).await,
        1,
        "the card says who asked"
    );

    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m2",
            "1",
            in_channel("C1"),
        ))
        .await
        .unwrap();
    assert!(answers(&rig).is_empty(), "a member never approves");

    route.submit(owner_says("o1", "1")).await.unwrap();
    assert_eq!(
        answers(&rig),
        vec![("p1".to_owned(), json!({"optionIndex": 0}), "o1".to_owned())]
    );
    assert_eq!(
        route
            .message("o1")
            .await
            .unwrap()
            .unwrap()
            .joined
            .as_deref(),
        Some("m1")
    );
}

/// MINOR 7 (e): with approvals open in two sessions a bare "1" is asked back and answers
/// neither; the card's tag picks one.
#[tokio::test]
async fn two_open_approvals_are_never_answered_by_a_bare_number() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.submit(member_in("C2", "n1", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "m1", question("p1", true)).await;
    open(&rig, &route, "n1", question("q1", true)).await;
    route.tick().await.unwrap();
    assert_eq!(owner_cards(&rig.pool, "1. ALPHA").await, 2);

    route.submit(owner_says("o1", "1")).await.unwrap();
    assert!(answers(&rig).is_empty(), "a bare number is asked back");
    assert!(route.message("o1").await.unwrap().unwrap().detail.is_some());

    let second = route.message("n1").await.unwrap().unwrap().session;
    let title = rig.sessions.load(&second).await.unwrap().title;
    let tag = card_tag(&rig.pool, &title).await;
    route
        .submit(owner_says("o2", &format!("#{tag} 2")))
        .await
        .unwrap();
    assert_eq!(
        answers(&rig),
        vec![("q1".to_owned(), json!({"optionIndex": 1}), "o2".to_owned())]
    );
}

/// The spend offer the QA saw in the supervisor's own pane (D-3).
fn spend_offer(id: &str) -> OpenPrompt {
    OpenPrompt {
        id: id.to_owned(),
        screen_revision: "r9".to_owned(),
        title: Some("Usage".to_owned()),
        question: "Extra usage is exhausted. Buy $20 of usage credits now?".to_owned(),
        options: vec!["Buy".to_owned(), "No".to_owned()],
        custom: None,
        approval: false,
    }
}

/// D-3: a spend offer in the owner's own app turn reaches the owner's conversation as his card
/// (on the old route an app turn showed nothing and it stayed pending), and his "No" there
/// declines it in that turn.
#[tokio::test]
async fn a_spend_offer_in_the_owners_app_turn_reaches_him_and_his_no_declines_it() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("q1", "go on")).await.unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "q1", spend_offer("p1")).await;
    route.tick().await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(
        owner_cards(&rig.pool, "Buy $20 of usage credits").await,
        1,
        "the owner is sent the offer with its options, once: {:?}",
        outbox(&rig.pool).await
    );
    assert!(answers(&rig).is_empty(), "nobody answered it for him");
    // B1: on the old route this answer took the session's step lock a second time and never
    // returned; the bound only turns that hang into a failure.
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        route.submit(owner_says("a1", "No")),
    )
    .await
    .expect("the owner's answer in his own session returns")
    .unwrap();
    assert_eq!(
        answers(&rig),
        vec![("p1".to_owned(), json!({"optionIndex": 1}), "a1".to_owned())]
    );
    // The lock was given back: the session still moves.
    tokio::time::timeout(std::time::Duration::from_secs(30), route.tick())
        .await
        .expect("the session's step is not held")
        .unwrap();
}

/// M1: with an approval card open in a channel, the owner's own turn asks a question. A bare "1"
/// fits both: it is asked back with every open question and its tag, and never run as a turn;
/// the tag of his own question answers it. On the old route the ask-back listed only the card,
/// his own question had no tag, and the "1" stayed queued to run later as a turn.
#[tokio::test]
async fn the_owners_own_question_is_answerable_while_another_card_is_open() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.submit(owner_says("q1", "pick a repo")).await.unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "m1", question("p1", true)).await;
    let own = OpenPrompt {
        id: "own".to_owned(),
        screen_revision: "r3".to_owned(),
        title: None,
        question: "Which repo should I use?".to_owned(),
        options: vec!["ferryx".to_owned(), "site".to_owned()],
        custom: None,
        approval: false,
    };
    open(&rig, &route, "q1", own).await;
    route.tick().await.unwrap();
    assert_eq!(owner_cards(&rig.pool, "1. ALPHA").await, 1);

    route.submit(owner_says("o1", "1")).await.unwrap();
    assert!(
        answers(&rig).is_empty(),
        "a \"1\" that fits both is asked back"
    );
    let asked = route.message("o1").await.unwrap().unwrap();
    assert_eq!(
        asked.state,
        MessageState::Cancelled,
        "it never runs as a turn"
    );
    let detail = asked.detail.expect("he is asked back");
    assert!(detail.contains("Which option do you choose"), "{detail}");
    let line = detail
        .lines()
        .find(|line| line.contains("Which repo should I use?"))
        .expect("his own question is listed with its tag");
    let tag = line
        .trim_start_matches('#')
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Cancelled);

    let picked = route
        .submit(owner_says("o2", &format!("#{tag} 2")))
        .await
        .unwrap();
    assert_eq!(
        answers(&rig),
        vec![("own".to_owned(), json!({"optionIndex": 1}), "o2".to_owned())]
    );
    assert_eq!(picked.joined.as_deref(), Some("q1"));

    // Words that fit only his own question answer it without a tag.
    open(
        &rig,
        &route,
        "q1",
        OpenPrompt {
            id: "own2".to_owned(),
            screen_revision: "r4".to_owned(),
            title: None,
            question: "Which branch?".to_owned(),
            options: vec!["main".to_owned(), "dev".to_owned()],
            custom: None,
            approval: false,
        },
    )
    .await;
    route.submit(owner_says("o3", "dev")).await.unwrap();
    assert_eq!(
        answers(&rig).last(),
        Some(&(
            "own2".to_owned(),
            json!({"optionIndex": 1}),
            "o3".to_owned()
        ))
    );
}

/// m1: the card's prompt closed and the next step has not told the owner yet. His bare "1" is
/// told it missed and never becomes a turn of its own, as it did on the old route.
#[tokio::test]
async fn a_bare_answer_to_a_card_that_just_closed_is_told_and_never_run() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    let pane = open(&rig, &route, "m1", question("p1", true)).await;
    route.tick().await.unwrap();
    assert_eq!(owner_cards(&rig.pool, "1. ALPHA").await, 1);
    {
        let mut state = rig.host.state();
        let reading = state.panes.get_mut(&pane).unwrap();
        reading.prompt_open = false;
        reading.prompt_id = None;
        reading.prompt = None;
    }
    route.submit(owner_says("o1", "1")).await.unwrap();
    let missed = route.message("o1").await.unwrap().unwrap();
    assert_eq!(missed.state, MessageState::Cancelled);
    assert!(missed.detail.is_some(), "he is told");
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Cancelled);
    assert!(answers(&rig).is_empty());
}

/// D-3: a member never answers a spend offer, not even in a channel turn of his own: the channel
/// gets no answerable card, his "1" is refused, and the owner is sent the card.
#[tokio::test]
async fn a_member_never_answers_a_spend_offer() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(member_in("C1", "m1", MEMBER)).await.unwrap();
    route.tick().await.unwrap();
    open(&rig, &route, "m1", spend_offer("p1")).await;
    route.tick().await.unwrap();
    let channel = SessionKey::new("slack", Some("T1"), "C1", Some("1.0"), "");
    assert_eq!(posted_to(&rig.pool, &channel, "1. Buy").await, 0);
    assert_eq!(owner_cards(&rig.pool, "Buy $20 of usage credits").await, 1);
    route
        .submit(from(
            SenderIn::Person(MEMBER.to_owned()),
            "m2",
            "1",
            in_channel("C1"),
        ))
        .await
        .unwrap();
    assert!(answers(&rig).is_empty(), "a member never decides a spend");
    assert_eq!(state_of(&route, "m2").await, MessageState::Accepted);
}
