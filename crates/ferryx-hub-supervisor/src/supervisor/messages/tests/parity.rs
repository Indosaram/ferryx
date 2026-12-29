//! origin/main behaviour of owner turns that the pane route restores (rows P1-P11 of the parity
//! audit), through the real route over the fake daemon.

use super::*;
use super::super::parity::kept_line;
use crate::supervisor::core_agent::{save_settings, CoreChoice, CoreSettings};
use crate::supervisor::turns::TurnRecord;

/// The owner's learnable words queued for memory, by source id.
async fn taught(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT source_id FROM supervisor_memory_sources WHERE action = 'ingest' ORDER BY rowid",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// (answered, turn status) of the owner's obligation for `source` on Slack.
async fn obligation(pool: &SqlitePool, source: &str) -> Option<(bool, String)> {
    sqlx::query_as(
        "SELECT answered_at IS NOT NULL, turn_status FROM owner_answer_obligations
          WHERE adapter = 'slack' AND source_message_id = ?",
    )
    .bind(source)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// P1: his own words teach owner memory from every surface; a quote, a resume, a repeated
/// request id, another person and a hub event never do.
#[tokio::test]
async fn only_the_owners_own_first_words_teach_his_memory() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(owner_says("o1", "I prefer pnpm for every project"))
        .await
        .unwrap();
    let repeated = route
        .submit(owner_says("o1", "I prefer pnpm for every project"))
        .await
        .unwrap();
    assert!(repeated.repeated);
    route
        .submit_quoted(owner_says("o2", "I prefer yarn for every project"))
        .await
        .unwrap();
    route
        .submit(owner_says("o1:resume:1", "I prefer bun for every project"))
        .await
        .unwrap();
    route
        .submit(in_thread_from(MEMBER, "m1", "I prefer npm for every project"))
        .await
        .unwrap();
    route
        .submit(event("e1", None, "I prefer deno for every project"))
        .await
        .unwrap();

    let sources = taught(&rig.pool).await;
    assert_eq!(sources.len(), 1, "{sources:?}");
    assert!(sources[0].ends_with(":o1"), "{sources:?}");
}

/// P2: a messenger reply that claims work started while the turn's own tool calls stored nothing
/// is corrected; a failed turn that had already registered something says not to send it again.
#[tokio::test]
async fn a_claim_with_nothing_stored_is_corrected_and_a_failure_names_what_was_kept() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "build the release"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", finished("On it, I started work on the release.")).await;
    let told = outbox(&rig.pool).await;
    assert!(
        told.iter().any(|(_, text)| text.contains(crate::chat::owner_reply::NO_GOAL_NOTICE)),
        "{told:?}"
    );

    assert_eq!(kept_line(&TurnRecord::default()), None);
    let queued = TurnRecord {
        queued: true,
        ..TurnRecord::default()
    };
    assert!(kept_line(&queued).is_some());
    let corrected = TurnRecord {
        corrected: vec![("g1".to_owned(), 2)],
        ..TurnRecord::default()
    };
    assert!(kept_line(&corrected).is_some());
}

/// P3: quick owner messages, one steered into the running turn, each end with an answer or a
/// stated outcome, so no continuation turn is needed for them.
#[tokio::test]
async fn quick_owner_messages_each_end_answered_without_a_continuation() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "build it"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    route
        .steer(in_thread_from(OWNER, "o2", "and lint it"))
        .await
        .unwrap();
    route
        .submit(in_thread_from(OWNER, "o3", "then deploy it"))
        .await
        .unwrap();

    rig.host.set_result("o2", finished("built and linted"));
    route.tick().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), route.wake.notified())
        .await
        .expect("the result task wakes the route");
    route.tick().await.unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o3", finished("deployed")).await;

    for id in ["o1", "o2", "o3"] {
        assert_eq!(state_of(&route, id).await, MessageState::Finished, "{id}");
    }
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM owner_answer_obligations WHERE answered_at IS NULL",
    )
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(open, 0, "no message is left for a continuation to answer");
    let told = outbox(&rig.pool).await;
    assert!(told.iter().any(|(_, text)| text.contains("built and linted")), "{told:?}");
    assert!(told.iter().any(|(_, text)| text.contains("deployed")), "{told:?}");
}

/// P4: an owner messenger message opens its obligation (holding and progress lines), which runs
/// with the turn and is answered by the one reply the route posts.
#[tokio::test]
async fn an_owner_messenger_message_holds_an_obligation_answered_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "check the deploy"))
        .await
        .unwrap();
    assert_eq!(obligation(&rig.pool, "o1").await.map(|(answered, _)| answered), Some(false));
    route.tick().await.unwrap();
    assert_eq!(
        obligation(&rig.pool, "o1").await.map(|(_, status)| status).as_deref(),
        Some("running")
    );
    settle(&route, &rig.host, "o1", finished("the deploy is green")).await;
    assert_eq!(obligation(&rig.pool, "o1").await.map(|(answered, _)| answered), Some(true));
    let told = outbox(&rig.pool).await;
    assert_eq!(
        told.iter().filter(|(_, text)| text.contains("the deploy is green")).count(),
        1,
        "{told:?}"
    );
    route.submit(in_thread_from(MEMBER, "m1", "and me?")).await.unwrap();
    assert_eq!(obligation(&rig.pool, "m1").await, None, "another person's message holds none");
}

/// P5: each conversation turn is one model call, which role health reads.
#[tokio::test]
async fn each_conversation_turn_is_logged_as_one_model_call() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "hello")).await.unwrap();
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o1",
        TurnOutcome::Finished {
            text: "hi".to_owned(),
            truncated: false,
            usage: Some(1234),
        },
    )
    .await;
    let calls: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "SELECT role, outcome, total_tokens FROM supervisor_model_calls ORDER BY rowid",
    )
    .fetch_all(&rig.pool)
    .await
    .unwrap();
    assert_eq!(
        calls,
        vec![("conversation".to_owned(), "ok".to_owned(), Some(1234))]
    );
}

async fn set_fallback(pool: &SqlitePool, model: &str) {
    save_settings(
        pool,
        &CoreSettings {
            core: CoreChoice {
                harness: "mhc".to_owned(),
                model: None,
            },
            fallback: Some(CoreChoice {
                harness: "mhc".to_owned(),
                model: Some(model.to_owned()),
            }),
        },
    )
    .await
    .unwrap();
}

fn agent_failed() -> TurnOutcome {
    TurnOutcome::Failed {
        code: "AGENT_FAILED".to_owned(),
        message: "upstream 500".to_owned(),
    }
}

/// P7: when the configured agent fails and the owner set a fallback, the fallback answers, the
/// reply says so, and the session gets its own agent back.
#[tokio::test]
async fn the_owners_fallback_answers_a_failed_message_and_says_so() {
    let rig = rig(true).await;
    set_fallback(&rig.pool, "backup-model").await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "summarize the day"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;

    assert!(route.message("o1:fallback").await.unwrap().is_some(), "the fallback got the message");
    route.tick().await.unwrap();
    assert!(handed_ids(&rig.host).contains(&"o1:fallback".to_owned()));
    let launched = rig.host.state().launches.last().cloned().unwrap();
    assert_eq!(launched.model.as_deref(), Some("backup-model"));
    settle(&route, &rig.host, "o1:fallback", finished("here is the summary")).await;

    let told = outbox(&rig.pool).await;
    let answer = told
        .iter()
        .find(|(_, text)| text.contains("here is the summary"))
        .unwrap_or_else(|| panic!("{told:?}"));
    assert!(answer.1.contains("backup-model"), "{answer:?}");
    assert!(
        !told.iter().any(|(_, text)| text.contains("upstream 500")),
        "the failure is not posted when the fallback answers: {told:?}"
    );
    let session = route.message("o1").await.unwrap().unwrap().session;
    let row = rig.sessions.load(&session).await.unwrap();
    assert_eq!(row.wanted.model, None, "the session's own choice is back");
}

/// P7: no fallback for a turn whose outcome is unknown, and none when the owner set none: the
/// resume ladder answers as before.
#[tokio::test]
async fn an_unknown_outcome_or_no_setting_never_falls_back() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "summarize the day"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;
    assert!(route.message("o1:fallback").await.unwrap().is_none());
    let ladder: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM owner_turn_attempts WHERE owner_turn = 'o1'")
            .fetch_one(&rig.pool)
            .await
            .unwrap();
    assert_eq!(ladder, 1, "the resume ladder takes it");

    set_fallback(&rig.pool, "backup-model").await;
    let held = TurnOutcome::Failed {
        code: MESSAGE_HELD.to_owned(),
        message: "held".to_owned(),
    };
    route
        .submit(in_thread_from(OWNER, "o2", "and tomorrow"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o2", held).await;
    assert!(route.message("o2:fallback").await.unwrap().is_none());
    route
        .submit(in_thread_from(OWNER, "o3", "and next week"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o3", TurnOutcome::Unknown { reason: None }).await;
    assert!(
        route.message("o3:fallback").await.unwrap().is_none(),
        "a message whose outcome is unknown is never run again by the fallback"
    );
}

/// P9: a messenger exchange is written to the chat transcript, so history and retry read it.
#[tokio::test]
async fn a_messenger_exchange_is_written_to_the_transcript() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "what changed today?"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", finished("three merges")).await;
    let key = SessionKey::new("slack", Some("T1"), "C1", Some("1.1"), "").storage_key();
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT role, content FROM messages WHERE session_key = ? ORDER BY sequence")
            .bind(key)
            .fetch_all(&rig.pool)
            .await
            .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0], ("user".to_owned(), "what changed today?".to_owned()));
    assert_eq!(rows[1].0, "assistant");
    assert!(rows[1].1.contains("three merges"), "{rows:?}");
}

/// P11: when the owner's message answered an open question and its turn failed, the failure
/// shows the question again so his next message can answer it.
#[tokio::test]
async fn a_failed_answer_shows_the_open_question_again() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let supervisor: String = sqlx::query_scalar("SELECT supervisor_id FROM supervisor_identity")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO supervisor_questions
            (question_id, supervisor_id, owner_principal, adapter, conversation_id, channel_id,
             missing, options_json, draft_json, status, created_at)
         VALUES ('q1', ?, ?, 'slack', 'slack:C1', 'C1', 'project',
                 '[{\"id\":\"p1\",\"name\":\"web\"},{\"id\":\"p2\",\"name\":\"api\"}]',
                 '{\"work\":{\"title\":\"Fix login\"}}', 'open', '2026-12-29T00:00:00Z')",
    )
    .bind(&supervisor)
    .bind(OWNER)
    .execute(&rig.pool)
    .await
    .unwrap();
    route
        .submit(in_thread_from(OWNER, "o1", "the web one"))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE owner_answer_obligations SET answers_question = 'q1'
          WHERE adapter = 'slack' AND source_message_id = 'o1'",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;
    let told = outbox(&rig.pool).await;
    let failure = told
        .iter()
        .find(|(_, text)| text.contains("upstream 500"))
        .unwrap_or_else(|| panic!("{told:?}"));
    assert!(failure.1.contains("web") && failure.1.contains("api"), "{failure:?}");
}
