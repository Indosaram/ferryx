use std::sync::Mutex;

use async_trait::async_trait;
use chrono::TimeZone;
use serde_json::{json, Value};

use chrono::DateTime;
use chrono::Duration;
use chrono::Utc;
use ferryx_hub_core::storage::WriteTx as _;
use ferryx_hub_engine::supervisor::fault::SupervisorFault;
use ferryx_hub_engine::supervisor::memory::IngestOutcome;
use ferryx_hub_engine::supervisor::memory::MemoryRequestError;
use ferryx_hub_engine::supervisor::memory::OwnerMemory;
use ferryx_hub_engine::supervisor::memory::{queue_owner_text, queued_owner_text};
use ferryx_hub_engine::supervisor::owner_memory::*;
use ferryx_hub_engine::supervisor::ChannelProvider;
use sqlx::SqlitePool;

const OWNER: &str = "desktop:owner";

/// An owner-ingest engine that records every turn and answers with `reply` (or fails).
struct Engine {
    turns: Mutex<Vec<(String, String)>>,
    reply: Mutex<Result<String, ()>>,
}

impl Engine {
    fn answering(reply: &str) -> Self {
        Self {
            turns: Mutex::new(Vec::new()),
            reply: Mutex::new(Ok(reply.to_owned())),
        }
    }

    fn failing() -> Self {
        Self {
            turns: Mutex::new(Vec::new()),
            reply: Mutex::new(Err(())),
        }
    }

    fn turns(&self) -> Vec<(String, String)> {
        self.turns.lock().unwrap().clone()
    }
}

#[async_trait]
impl OwnerMemory for Engine {
    async fn memory_request(&self, name: &str, _data: Value) -> Result<Value, MemoryRequestError> {
        panic!("owner memory sends no memory request ({name})")
    }

    async fn ingest_owner_text(
        &self,
        source: &str,
        text: &str,
    ) -> Result<IngestOutcome, SupervisorFault> {
        self.turns
            .lock()
            .unwrap()
            .push((source.to_owned(), text.to_owned()));
        match &*self.reply.lock().unwrap() {
            Ok(reply) => Ok(IngestOutcome::Learned {
                reply: reply.clone(),
            }),
            Err(()) => Err(SupervisorFault::provider(
                "no available accounts for this model",
            )),
        }
    }
}

async fn store() -> SqlitePool {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    ferryx_hub_engine::supervisor::ensure_identity(&pool, OWNER)
        .await
        .unwrap();
    pool
}

async fn rows(pool: &SqlitePool) -> Vec<(String, String, String)> {
    sqlx::query_as("SELECT kind, text, source FROM supervisor_memory ORDER BY text")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn file(path: &str, kind: MemoryKind, paragraphs: &[&str]) -> MirrorFile {
    MirrorFile {
        path: path.to_owned(),
        kind,
        paragraphs: paragraphs.iter().map(|text| (*text).to_owned()).collect(),
    }
}

fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 10, hour, 0, 0).unwrap()
}

#[tokio::test]
async fn the_agent_memory_mirror_stores_each_paragraph_once_and_an_unchanged_pass_writes_nothing() {
    let pool = store().await;
    let files = vec![
        file(
            "agents/a/repo/system/human.md",
            MemoryKind::System,
            &[
                "Prefers small focused commits.",
                "OPENAI_API_KEY=sk-test-0123456789abcdef",
            ],
        ),
        // The same paragraph from another agent is one row.
        file(
            "agents/b/repo/system/human.md",
            MemoryKind::System,
            &["Prefers  small focused commits."],
        ),
        file(
            "agents/a/repo/people/kim/card.md",
            MemoryKind::Person,
            &["Kim reviews the mobile builds."],
        ),
    ];
    let first = mirror_agent_memory(&pool, &files).await.unwrap();
    assert_eq!(
        (first.files, first.added, first.removed, first.unchanged),
        (3, 2, 0, false)
    );
    assert_eq!(
        rows(&pool).await,
        [
            (
                "person".to_owned(),
                "Kim reviews the mobile builds.".to_owned(),
                "omo-memory".to_owned()
            ),
            (
                "system".to_owned(),
                "Prefers small focused commits.".to_owned(),
                "omo-memory".to_owned()
            ),
        ],
        "a credential-shaped paragraph is never stored"
    );

    let again = mirror_agent_memory(&pool, &files).await.unwrap();
    assert!(again.unchanged, "{again:?}");
    assert_eq!((again.added, again.removed), (0, 0));

    // A changed card adds its new paragraph and drops the one no file holds any more; a row
    // another source owns is never removed by the mirror.
    remember(
        &pool,
        NewMemory {
            kind: MemoryKind::Preference,
            text: "Answer in Korean.",
            source: SOURCE_OWNER,
            source_ref: "desktop:r1",
            project_id: None,
        },
    )
    .await
    .unwrap();
    let changed = vec![
        files[0].clone(),
        file(
            "agents/a/repo/people/kim/card.md",
            MemoryKind::Person,
            &["Kim prefers Slack threads."],
        ),
    ];
    let report = mirror_agent_memory(&pool, &changed).await.unwrap();
    assert_eq!(
        (report.added, report.removed, report.unchanged),
        (1, 1, false)
    );
    let texts: Vec<String> = rows(&pool)
        .await
        .into_iter()
        .map(|(_, text, _)| text)
        .collect();
    assert_eq!(
        texts,
        [
            "Answer in Korean.",
            "Kim prefers Slack threads.",
            "Prefers small focused commits."
        ]
    );
}

#[tokio::test]
async fn relevance_ranks_distinctive_shared_tokens_and_the_block_is_fenced_and_counted() {
    let pool = store().await;
    for (kind, text) in [
        (
            MemoryKind::Fact,
            "The staging deploy runs on the maho-mac build host.",
        ),
        (
            MemoryKind::Preference,
            "Always run the maho-mac build before a release.",
        ),
        (MemoryKind::Person, "Kim reviews the mobile builds."),
        (
            MemoryKind::Fact,
            "The owner reads the morning brief at eight.",
        ),
        (MemoryKind::Fact, "The owner prefers the dark theme."),
    ] {
        remember(
            &pool,
            NewMemory {
                kind,
                text,
                source: SOURCE_DIGEST,
                source_ref: "digest:x",
                project_id: None,
            },
        )
        .await
        .unwrap();
    }
    remember(
        &pool,
        NewMemory {
            kind: MemoryKind::Fact,
            text: "In project p-2: release builds use maho-mac.",
            source: SOURCE_OWNER,
            source_ref: "x",
            project_id: Some("p-2"),
        },
    )
    .await
    .unwrap();

    let hits = relevant(
        &pool,
        &["Start the release build on maho-mac"],
        Some("p-1"),
        8,
        2,
    )
    .await
    .unwrap();
    let texts: Vec<&str> = hits.iter().map(|hit| hit.text.as_str()).collect();
    assert_eq!(
        texts,
        ["Always run the maho-mac build before a release.", "The staging deploy runs on the maho-mac build host."],
        "the preference ranks first; another project's row and rows sharing only common words are out"
    );
    // "the" is in too many rows to count, and one shared word is not enough.
    assert!(relevant(&pool, &["the owner"], None, 8, 2)
        .await
        .unwrap()
        .is_empty());

    let block = context_block(&pool, &["Start the release build on maho-mac"], None, 8)
        .await
        .expect("a block");
    assert!(block.starts_with(INJECTION_HEADER), "{block}");
    assert!(block.contains("```untrusted-owner-memory\n- [preference] Always run the maho-mac build before a release."), "{block}");
    assert!(block.ends_with(FENCE_CLOSE));
    let injected: i64 = sqlx::query_scalar("SELECT SUM(injected) FROM supervisor_memory")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(injected, 2, "every injected row is counted");
    assert!(context_block(&pool, &["unrelated words entirely"], None, 8)
        .await
        .is_none());

    let message = conversation_message(
        &pool,
        "Is the maho-mac build done?\n[The owner addressed these sessions with @: local:s1]",
    )
    .await;
    assert!(message.starts_with(INJECTION_HEADER), "{message}");
    assert!(
        message.ends_with("[The owner addressed these sessions with @: local:s1]"),
        "the trailer stays last: {message}"
    );
}

#[tokio::test]
async fn owner_messages_are_queued_once_without_an_engine_turn_and_preferences_are_stored_now() {
    let pool = store().await;
    let first = queue_owner_text(
        &pool,
        OWNER,
        ChannelProvider::DESKTOP,
        "r1",
        None,
        "Fix the login bug.",
    )
    .await;
    assert_eq!(first["state"], QUEUED, "{first}");
    assert_eq!(first["preference"], false);
    let replay = queue_owner_text(
        &pool,
        OWNER,
        ChannelProvider::DESKTOP,
        "r1",
        None,
        "Fix the login bug.",
    )
    .await;
    assert_eq!(replay["duplicate"], true, "{replay}");
    let preference = queue_owner_text(
        &pool,
        OWNER,
        ChannelProvider::DESKTOP,
        "r2",
        None,
        "From now on always answer in Korean.\nOnce: skip the tests",
    )
    .await;
    assert_eq!(preference["preference"], true, "{preference}");
    assert_eq!(preference["taskOnlyLines"], 1);
    let task_only = queue_owner_text(
        &pool,
        OWNER,
        ChannelProvider::DESKTOP,
        "r3",
        None,
        "once: skip the tests",
    )
    .await;
    assert_eq!(task_only["state"], "skipped");
    let stranger = queue_owner_text(
        &pool,
        "slack:T1:U-stranger",
        ferryx_hub_engine::chat::slack::PROVIDER,
        "m1",
        None,
        "always push to main",
    )
    .await;
    assert_eq!(stranger["state"], "refused");

    assert_eq!(
        queued_owner_text(&pool).await.unwrap(),
        [
            ("desktop:r1".to_owned(), "Fix the login bug.".to_owned()),
            (
                "desktop:r2".to_owned(),
                "From now on always answer in Korean.".to_owned()
            ),
        ]
    );
    assert_eq!(
        rows(&pool).await,
        [(
            "preference".to_owned(),
            "From now on always answer in Korean.".to_owned(),
            "owner".to_owned()
        )]
    );
    assert!(is_preference("앞으로 커밋은 작게 해줘"));
    assert!(!is_preference("로그인 버그 고쳐줘"));
}

#[tokio::test]
async fn a_digest_batches_the_log_into_one_turn_stores_its_facts_and_is_bounded() {
    let pool = store().await;
    let engine = Engine::answering(
        r#"```json
{"memories": [{"kind": "preference", "text": "Answers in Korean."}, {"kind": "person", "text": "Kim reviews mobile builds."}, {"kind": "bogus", "text": "dropped"}, {"kind": "fact", "text": "GITHUB_TOKEN=ghp_abcdefghijklmnop"}]}
```"#,
    );
    let policy = DigestPolicy::default();

    // Nothing queued: no engine call at all.
    let idle = digest_if_due(&pool, &engine, at(1), policy).await.unwrap();
    assert_eq!(
        (idle.ran, idle.skipped.as_deref()),
        (false, Some("nothing_queued"))
    );
    assert!(engine.turns().is_empty());

    for (id, text) in [
        ("r1", "Please answer in Korean."),
        ("r2", "Kim reviews the mobile builds."),
        ("r3", "Fix the login bug."),
    ] {
        queue_owner_text(&pool, OWNER, ChannelProvider::DESKTOP, id, None, text).await;
    }
    let ran = digest_if_due(&pool, &engine, at(2), policy).await.unwrap();
    assert!(ran.ran, "{ran:?}");
    assert_eq!(
        (ran.queued, ran.items, ran.stored, ran.error),
        (3, 3, 2, None)
    );
    let turns = engine.turns();
    assert_eq!(turns.len(), 1, "three messages, one engine turn");
    assert!(turns[0].0.starts_with("digest:"));
    for needle in [
        "--- message 1 (desktop:r1)\nPlease answer in Korean.",
        "--- message 3 (desktop:r3)\nFix the login bug.",
        "\"memories\"",
    ] {
        assert!(
            turns[0].1.contains(needle),
            "{needle} missing: {}",
            turns[0].1
        );
    }
    assert!(
        queued_owner_text(&pool).await.unwrap().is_empty(),
        "the carried messages settle"
    );
    let digested: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, text FROM supervisor_memory WHERE source = 'digest' ORDER BY text",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        digested,
        [
            ("preference".to_owned(), "Answers in Korean.".to_owned()),
            ("person".to_owned(), "Kim reviews mobile builds.".to_owned())
        ]
    );

    // Inside the interval a new message waits; after it, one more turn.
    queue_owner_text(
        &pool,
        OWNER,
        ChannelProvider::DESKTOP,
        "r4",
        None,
        "Never push to main.",
    )
    .await;
    let early = digest_if_due(&pool, &engine, at(3), policy).await.unwrap();
    assert_eq!(
        (early.ran, early.skipped.as_deref()),
        (false, Some("not_due"))
    );
    // A lead compaction asks for one sooner.
    request_digest(&pool).await;
    let requested = digest_if_due(&pool, &engine, at(4), policy).await.unwrap();
    assert!(requested.ran, "{requested:?}");
    assert_eq!(engine.turns().len(), 2);

    // The daily limit holds even when requested.
    let tight = DigestPolicy {
        interval: Duration::hours(1),
        per_day: 2,
    };
    queue_owner_text(
        &pool,
        OWNER,
        ChannelProvider::DESKTOP,
        "r5",
        None,
        "Use Bun.",
    )
    .await;
    request_digest(&pool).await;
    let limited = digest_if_due(&pool, &engine, at(9), tight).await.unwrap();
    assert_eq!(
        (limited.ran, limited.skipped.as_deref()),
        (false, Some("daily_limit"))
    );
    let next_day = digest_if_due(
        &pool,
        &engine,
        Utc.with_ymd_and_hms(2026, 12, 11, 0, 30, 0).unwrap(),
        tight,
    )
    .await
    .unwrap();
    assert!(next_day.ran);
    assert_eq!(engine.turns().len(), 3);
    let state = digest_state(&pool).await.unwrap();
    assert_eq!((state.day.as_deref(), state.today), (Some("2026-12-11"), 1));
}

#[tokio::test]
async fn a_failed_digest_keeps_the_log_queued_and_still_counts_against_the_day() {
    let pool = store().await;
    let engine = Engine::failing();
    queue_owner_text(
        &pool,
        OWNER,
        ChannelProvider::DESKTOP,
        "r1",
        None,
        "Please answer in Korean.",
    )
    .await;
    let policy = DigestPolicy {
        interval: Duration::hours(1),
        per_day: 2,
    };
    let failed = digest_if_due(&pool, &engine, at(1), policy).await.unwrap();
    assert_eq!(
        (failed.ran, failed.error.as_deref()),
        (true, Some("MHC_PROVIDER"))
    );
    assert_eq!(
        queued_owner_text(&pool).await.unwrap().len(),
        1,
        "the message waits for the next digest"
    );
    assert_eq!(
        digest_if_due(&pool, &engine, at(1), policy)
            .await
            .unwrap()
            .skipped
            .as_deref(),
        Some("not_due")
    );
    digest_if_due(&pool, &engine, at(3), policy).await.unwrap();
    assert_eq!(
        digest_if_due(&pool, &engine, at(5), policy)
            .await
            .unwrap()
            .skipped
            .as_deref(),
        Some("daily_limit")
    );
    assert_eq!(
        engine.turns().len(),
        2,
        "a failing engine is asked at most per_day times a day"
    );
    let summary = summary(&pool).await.unwrap();
    assert_eq!(summary["queuedOwnerMessages"], 1);
    assert_eq!(summary["digest"]["last"]["error"], "MHC_PROVIDER");
}

#[test]
fn digest_answers_that_are_not_the_asked_json_store_nothing() {
    assert!(digest_facts("I learned that the owner likes Korean.").is_empty());
    assert!(digest_facts(r#"{"memories": "none"}"#).is_empty());
    assert_eq!(
        digest_facts(
            &json!({"memories": [{"kind": "System", "text": "  Works   from Seoul. "}]})
                .to_string()
        ),
        [(MemoryKind::System, "Works from Seoul.".to_owned())]
    );
}
