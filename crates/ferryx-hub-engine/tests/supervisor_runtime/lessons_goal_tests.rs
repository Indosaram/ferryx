use chrono::{DateTime, Duration, Utc};
use ferryx_hub_engine::error::Result as HubResult;
use ferryx_hub_engine::judge::{parse_json_loose, Judge, Purpose};
use ferryx_hub_engine::storage::WriteTx;
use ferryx_hub_engine::supervisor::lessons::*;
use serde::Serialize;
use sqlx::sqlite::SqliteRow;
use sqlx::{Connection, Row, SqliteConnection, SqlitePool};
use uuid::Uuid;

const PROJECT: &str = "project-a";

const OTHER: &str = "project-b";

async fn pool() -> SqlitePool {
    ferryx_hub_engine::storage::memory().await.unwrap()
}

async fn lesson(pool: &SqlitePool, project: &str, rule: &str) -> Lesson {
    record(
        pool,
        LessonDraft {
            domain: LessonDomain::Goal,
            project,
            rule,
            rationale: "seen in an earlier goal",
            keywords: "tests",
            evidence_ref: "goal:1#r2",
        },
        |_| true,
    )
    .await
    .unwrap()
    .unwrap()
}

async fn owner_project(pool: &SqlitePool) -> String {
    let identity = ferryx_hub_engine::supervisor::ensure_identity(pool, "slack:T1:U-owner")
        .await
        .unwrap();
    let project = ferryx_hub_engine::supervisor::create_project(
        pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/example/ferryx",
    )
    .await
    .unwrap();
    ferryx_hub_engine::supervisor::bind_project_host(
        pool,
        &project.project_id,
        "host-a",
        "/home/owner/code/ferryx/.git",
    )
    .await
    .unwrap();
    project.project_id
}

/// Submits one goal through admission; returns its goal id.
async fn submit(pool: &SqlitePool, message_id: &str) -> String {
    use ferryx_hub_engine::goals::contract::RequirementSpec;
    use ferryx_hub_engine::supervisor::admission::{
        submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
    };
    let actor = ActorContext {
        principal: "slack:T1:U-owner".into(),
        source_adapter: ferryx_hub_engine::supervisor::ChannelProvider::messenger("slack"),
        source_message_id: message_id.into(),
        source_body: "Create result.txt containing READY.".into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    };
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: format!("Write result.txt ({message_id})"),
        instruction: "Create result.txt containing READY.".into(),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    };
    match submit_work(
        pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        &actor,
        &work,
    )
    .await
    .unwrap()
    {
        SubmitOutcome::Admitted(admitted) | SubmitOutcome::AwaitingOwner(admitted) => {
            admitted.receipt.goal_id
        }
        other => panic!("expected an admitted goal, got {other:?}"),
    }
}

async fn injections_of(pool: &SqlitePool, subject: &str) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT memory_id, outcome FROM supervisor_memory_injections
          WHERE subject_ref = ? ORDER BY memory_id",
    )
    .bind(subject)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

#[tokio::test]
async fn injection_is_recorded_per_goal() {
    let pool = pool().await;
    let project = owner_project(&pool).await;
    let first = lesson(&pool, &project, "run verify.sh before reporting").await;
    let second = lesson(&pool, &project, "keep result.txt to one line").await;
    let elsewhere = lesson(&pool, OTHER, "unrelated project rule").await;

    let goal = submit(&pool, "m-1").await;
    let rows = injections_of(&pool, &goal_subject(&goal)).await;
    let expected = sorted(vec![first.id.clone(), second.id.clone()]);
    assert_eq!(
        rows.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        expected
    );
    assert!(rows.iter().all(|(_, outcome)| outcome.is_none()));
    let instruction: String = sqlx::query_scalar(
        "SELECT instruction FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id LIMIT 1",
    )
    .bind(&goal)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(instruction.contains(INJECTION_HEADER), "{instruction}");
    assert!(instruction.contains("run verify.sh before reporting"));

    // A second goal gets its own rows; the first goal's rows are unchanged.
    let other_goal = submit(&pool, "m-2").await;
    assert_eq!(
        injections_of(&pool, &goal_subject(&other_goal)).await.len(),
        2
    );
    assert_eq!(injections_of(&pool, &goal_subject(&goal)).await.len(), 2);
    let foreign: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_memory_injections WHERE memory_id = ?")
            .bind(&elsewhere.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(foreign, 0);

    // Recording the same injection again keeps one row.
    note_injected(&pool, &goal_subject(&goal), std::slice::from_ref(&first.id))
        .await
        .unwrap();
    assert_eq!(injections_of(&pool, &goal_subject(&goal)).await.len(), 2);
}

#[tokio::test]
async fn failed_goal_marks_them_hurt_and_two_hurts_make_ineffective() {
    let pool = pool().await;
    let project = owner_project(&pool).await;
    let rule = lesson(&pool, &project, "skip the slow verifier").await;
    // The judge finds no lesson in the failures, so only the counts move.
    let judge = Judge::forced("no_lesson");
    for message_id in ["m-1", "m-2"] {
        let goal = submit(&pool, message_id).await;
        let subject = goal_subject(&goal);
        assert_eq!(injections_of(&pool, &subject).await.len(), 1);
        let written = goal_failed(&pool, &judge, &goal, "verify.sh kept failing.", None)
            .await
            .unwrap();
        assert!(written.is_none());
        assert_eq!(
            injections_of(&pool, &subject).await,
            vec![(rule.id.clone(), Some("hurt".to_owned()))]
        );
    }
    let after = get(&pool, &rule.id).await.unwrap().unwrap();
    assert_eq!((after.hurt, after.state), (2, LessonState::Ineffective));
    assert_eq!(list(&pool, &project).await.unwrap().len(), 1);

    // When the judge does find a lesson, the failed goal is its evidence.
    let goal = submit(&pool, "m-3").await;
    let written = goal_failed(
        &pool,
        &Judge::forced("lesson"),
        &goal,
        "Run verify.sh after every edit. The worker skipped it twice.",
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(written.rule, "Run verify.sh after every edit.");
    assert_eq!(written.evidence_ref, goal_subject(&goal));
    assert_eq!(written.project, project);
    assert_eq!(written.state, LessonState::Candidate);
}

struct FixedText(String);

#[async_trait::async_trait]
impl ferryx_hub_engine::lanes::kibitzer::ModelTurn for FixedText {
    async fn complete(&self, _prompt: &str) -> HubResult<String> {
        Ok(self.0.to_owned())
    }
}

fn author_judge(text: &str) -> Judge {
    use std::sync::{Arc, Mutex};

    Judge::scripted(|purpose, _, options| {
        assert_eq!(purpose, Purpose::LessonReflect);
        assert_eq!(options, REFLECT_OPTIONS);
        "lesson".to_owned()
    })
    .with_fallback(Arc::new(FixedText(text.to_owned())))
    .with_breaker(Arc::new(Mutex::new(
        ferryx_hub_engine::judge::Breaker::default(),
    )))
}

#[tokio::test]
async fn reflect_authors_structured_rule_keywords_and_rationale() {
    let pool = pool().await;
    let judge = author_judge(
        r#"{"rule":"Run focused tests before reporting success.","keywords":"cargo, tests","rationale":"Focused checks catch regressions early."}"#,
    );
    let written = reflect(
        &pool,
        &judge,
        LessonDomain::Goal,
        PROJECT,
        "A worker skipped verification. The regression escaped.",
        "goal:authored",
        |_| true,
    )
    .await
    .unwrap()
    .unwrap();
    let stored = get(&pool, &written.id).await.unwrap().unwrap();
    assert_eq!(stored.rule, "Run focused tests before reporting success.");
    assert_eq!(stored.keywords, "cargo, tests");
    assert_eq!(stored.rationale, "Focused checks catch regressions early.");
    assert_eq!(stored, written);
}

#[tokio::test]
async fn reflect_broken_author_text_keeps_summary_lesson() {
    let pool = pool().await;
    let judge = author_judge("not a JSON response");
    let summary = "Verification was skipped. A regression escaped.";
    let written = reflect(
        &pool,
        &judge,
        LessonDomain::Goal,
        PROJECT,
        summary,
        "goal:broken",
        |_| true,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(written.rule, rule_from_summary(summary));
    assert_eq!(get(&pool, &written.id).await.unwrap(), Some(written));
}

#[tokio::test]
async fn reflect_invalid_authored_rules_use_summary_and_normalize_keywords() {
    let pool = pool().await;
    let summary = "Verification was skipped. A regression escaped.";
    let long = "x".repeat(MAX_RULE_CHARS + 1);
    for (index, rule) in ["", "   ", long.as_str()].into_iter().enumerate() {
        let text = serde_json::json!({
            "rule": rule, "keywords": " Cargo, TESTS, cargo, ", "rationale": "observed failure"
        })
        .to_string();
        let judge = author_judge(&text);
        let written = reflect(
            &pool,
            &judge,
            LessonDomain::Goal,
            PROJECT,
            summary,
            &format!("goal:invalid-{index}"),
            |_| true,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(written.rule, rule_from_summary(summary));
        assert_eq!(written.keywords, "cargo, tests");
    }
}
