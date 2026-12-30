//! Which question a message to a pane session points at.
use serde_json::json;

use super::*;
use crate::supervisor::questions::{QuestionDraft, QuestionOption};
use crate::supervisor::{ensure_identity, identity_of};

const OWNER: &str = "slack:T1:UOWNER";
const OTHER: &str = "slack:T1:UOTHER";
fn slack() -> ChannelProvider {
    "slack".parse().unwrap()
}

async fn pool() -> SqlitePool {
    let pool = crate::storage::memory().await.unwrap();
    ensure_identity(&pool, OWNER).await.unwrap();
    pool
}

/// An open project question of `owner` in Slack channel C1.
async fn ask(pool: &SqlitePool, owner: &str, title: &str) -> String {
    ask_for(pool, owner, title, "project").await
}

/// An open question of `owner` in Slack channel C1 for `missing`.
async fn ask_for(pool: &SqlitePool, owner: &str, title: &str, missing: &str) -> String {
    let identity = match identity_of(pool, owner).await.unwrap() {
        Some(identity) => identity,
        None => ensure_identity(pool, owner).await.unwrap(),
    };
    let work = serde_json::from_value(json!({
        "title": title, "instruction": "", "requirements": [],
    }))
    .unwrap();
    let draft = QuestionDraft {
        work,
        parts: Vec::new(),
        supervisor_id: identity.supervisor_id,
        owner_principal: owner.to_owned(),
        adapter: slack(),
        conversation_id: "slack:C1".to_owned(),
        channel_id: "C1".to_owned(),
        thread_id: String::new(),
        missing: missing.to_owned(),
        asked_by: None,
        follows: None,
    };
    let options = ["ferryx", "site"].map(|name| QuestionOption {
        id: name.to_owned(),
        name: name.to_owned(),
        path: None,
    });
    questions::ask(pool, &draft, &options).await.unwrap().0
}

/// The bot's post `message` in C1 that showed `asks`.
async fn post(pool: &SqlitePool, message: &str, asks: &[&str]) {
    sqlx::query(
        "INSERT INTO chat_posts(platform, channel_id, thread_id, message_id, posted_at, asks_json)
         VALUES('slack', 'C1', NULL, ?, '2026-12-29T00:00:00Z', ?)",
    )
    .bind(message)
    .bind(json!(asks).to_string())
    .execute(pool)
    .await
    .unwrap();
}

/// `principal`'s message `body` in C1.
fn said(principal: &str, body: &str) -> ActorContext {
    ActorContext {
        principal: principal.to_owned(),
        source_adapter: slack(),
        source_message_id: format!("m-{body}"),
        source_body: body.to_owned(),
        original_body: None,
        channel_binding_id: None,
        choices: Default::default(),
    }
}

fn c1(owner: &str) -> Place<'_> {
    Place {
        owner,
        adapter: slack(),
        conversation_id: "slack:C1",
        channel_id: "C1",
        thread_id: None,
    }
}

async fn status(pool: &SqlitePool, question_id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE question_id = ?")
        .bind(question_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The bot's post `message` in C1, sent just now, that showed `asks`.
async fn post_now(pool: &SqlitePool, message: &str, asks: &[&str]) {
    sqlx::query(
        "INSERT INTO chat_posts(platform, channel_id, thread_id, message_id, posted_at, asks_json)
         VALUES('slack', 'C1', NULL, ?, ?, ?)",
    )
    .bind(message)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(json!(asks).to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn reference(pool: &SqlitePool, request_id: &str) -> Option<Reference> {
    turn_reference(pool, slack(), OWNER, request_id)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_message_that_points_at_nothing_has_no_reference() {
    let pool = pool().await;
    ask(&pool, OWNER, "Fix the login").await;
    assert_eq!(reference(&pool, "m1").await, None);
}

#[tokio::test]
async fn the_question_an_app_named_is_the_turn_s_reference_and_the_first_record_stays() {
    let pool = pool().await;
    let (first, second) = (ask(&pool, OWNER, "A").await, ask(&pool, OWNER, "B").await);
    note_reference(&pool, "m1", &Reference::Question(first.clone()))
        .await
        .unwrap();
    note_reference(&pool, "m1", &Reference::Question(second))
        .await
        .unwrap();
    assert_eq!(
        reference(&pool, "m1").await,
        Some(Reference::Question(first))
    );
}

#[tokio::test]
async fn a_reply_to_the_older_of_two_question_posts_points_at_that_question() {
    let pool = pool().await;
    let older = ask(&pool, OWNER, "Fix the login").await;
    let newer = ask(&pool, OWNER, "Fix the logout").await;
    post(&pool, "p1", &[&older]).await;
    post(&pool, "p2", &[&newer]).await;
    note_reference(&pool, "m1", &Reference::Message("p1".into()))
        .await
        .unwrap();
    assert_eq!(
        reference(&pool, "m1").await,
        Some(Reference::Question(older))
    );
}

#[tokio::test]
async fn a_reply_to_a_post_that_showed_no_question_of_the_owner_points_at_nothing() {
    let pool = pool().await;
    let theirs = ask(&pool, OTHER, "Their question").await;
    post(&pool, "p1", &[&theirs]).await;
    post(&pool, "p2", &[]).await;
    note_reference(&pool, "m1", &Reference::Message("p1".into()))
        .await
        .unwrap();
    note_reference(&pool, "m2", &Reference::Message("p2".into()))
        .await
        .unwrap();
    assert_eq!(reference(&pool, "m1").await, None);
    assert_eq!(reference(&pool, "m2").await, None);
}

#[tokio::test]
async fn a_reply_to_an_answered_question_never_answers_its_follow_up() {
    let pool = pool().await;
    let answered = ask(&pool, OWNER, "Fix the login").await;
    post(&pool, "p1", &[&answered]).await;
    let follow_up = ask(&pool, OWNER, "Which host").await;
    sqlx::query(
        "UPDATE supervisor_questions SET status = 'answered', answered_at = '2026-12-29T00:00:01Z'
          WHERE question_id = ?",
    )
    .bind(&answered)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE supervisor_questions SET draft_json = json_set(draft_json, '$.follows', ?)
          WHERE question_id = ?",
    )
    .bind(&answered)
    .bind(&follow_up)
    .execute(&pool)
    .await
    .unwrap();
    note_reference(&pool, "m1", &Reference::Message("p1".into()))
        .await
        .unwrap();
    let pointed = reference(&pool, "m1").await;
    assert_eq!(pointed, Some(Reference::Question(answered.clone())));

    let actor = ActorContext {
        principal: OWNER.to_owned(),
        source_adapter: slack(),
        source_message_id: "pane:default:m1".to_owned(),
        source_body: "1".to_owned(),
        original_body: None,
        channel_binding_id: None,
        choices: Default::default(),
    };
    let conversation = questions::Conversation::channel(slack(), "default");
    let bound = questions::bind(&pool, &actor, &conversation, pointed.as_ref(), true)
        .await
        .unwrap();
    assert_eq!(
        bound, None,
        "the follow-up {follow_up} is not what the reply quoted"
    );
}

/// A question an older hub's core asked is answered at intake: the owner's "1" becomes the answer
/// text, the question closes, and the same number sent later answers nothing.
#[tokio::test]
async fn the_owner_s_number_answers_an_open_core_question_once() {
    let pool = pool().await;
    let asked = ask_for(&pool, OWNER, "Which database", questions::CORE_QUESTION).await;
    post_now(&pool, "p1", &[&asked]).await;
    let answer = take_answer(&pool, &c1(OWNER), &said(OWNER, "1"), None, true).await;
    assert_eq!(
        answer.as_deref(),
        Some("The owner's answer to your question \"Which database\": ferryx")
    );
    assert_eq!(status(&pool, &asked).await, "answered");
    // A later message with the same number (the same one delivered again keeps its answer).
    let later = ActorContext {
        source_message_id: "m-later".to_owned(),
        ..said(OWNER, "1")
    };
    let again = take_answer(&pool, &c1(OWNER), &later, None, true).await;
    assert_eq!(again, None);
}

/// Somebody else's reply never answers the owner's core question, and leaves it open.
#[tokio::test]
async fn somebody_else_s_reply_never_answers_the_owner_s_core_question() {
    let pool = pool().await;
    let asked = ask_for(&pool, OWNER, "Which database", questions::CORE_QUESTION).await;
    let reference = Reference::Question(asked.clone());
    let answer = take_answer(&pool, &c1(OTHER), &said(OTHER, "1"), Some(&reference), true).await;
    assert_eq!(answer, None);
    assert_eq!(status(&pool, &asked).await, "open");
}

/// With no reference, a short reply answers the newest open question of the owner; a closed one
/// is never answered again.
#[tokio::test]
async fn a_bare_number_answers_the_newest_open_question_and_never_a_closed_one() {
    let pool = pool().await;
    let older = ask(&pool, OWNER, "Fix the login").await;
    let newer = ask(&pool, OWNER, "Fix the logout").await;
    post_now(&pool, "p1", &[&older, &newer]).await;
    let conversation = questions::Conversation::channel(slack(), "C1");
    let bound = questions::bind(&pool, &said(OWNER, "1"), &conversation, None, true)
        .await
        .unwrap()
        .map(|bound| bound.question_id);
    assert_eq!(bound.as_deref(), Some(newer.as_str()), "not {older}");
    sqlx::query("UPDATE supervisor_questions SET status = 'answered', answered_at = ?")
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    let late = questions::bind(&pool, &said(OWNER, "1"), &conversation, None, true)
        .await
        .unwrap();
    assert_eq!(late.map(|bound| bound.question_id), None);
}
