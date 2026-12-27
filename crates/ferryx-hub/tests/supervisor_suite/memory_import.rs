use chrono::{TimeZone, Utc};
use sqlx::SqlitePool;

use ferryx_hub::supervisor::fault::SupervisorFault;
use ferryx_hub::supervisor::memory::{IngestOutcome, MemoryRequestError, OwnerMemory};
use ferryx_hub::supervisor::memory_import::{daily_tokens, OMO_MEMORY_CAUSE};
use ferryx_hub::supervisor::{
    ensure_identity,
    memory_import::{import_sessions_budgeted, ImportBounds, ImportSession, ImportTurn},
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

async fn store() -> SqlitePool {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ensure_identity(&pool, "desktop:owner").await.unwrap();
    pool
}

fn one_session() -> Vec<ImportSession> {
    vec![ImportSession {
        provider: "claude".into(),
        session_id: "c-1".into(),
        cwd: None,
        turns: vec![
            ImportTurn {
                ordinal: 0,
                text: "Prefer focused commits".into(),
            },
            ImportTurn {
                ordinal: 1,
                text: "Fix the login bug".into(),
            },
        ],
    }]
}

#[tokio::test]
async fn an_import_makes_no_engine_call_and_a_digest_learns_it_in_one_turn() {
    // Given: an owner identity and two owner turns of an earlier session.
    let pool = store().await;
    let memory = Arc::new(CountingMemory::default());
    // When: the turns are imported, twice.
    let report = import_sessions_budgeted(
        &pool,
        "desktop:owner",
        one_session(),
        ImportBounds::default(),
        None,
    )
    .await
    .unwrap();
    let again = import_sessions_budgeted(
        &pool,
        "desktop:owner",
        one_session(),
        ImportBounds::default(),
        None,
    )
    .await
    .unwrap();
    // Then: both turns are queued once, and no engine call was made.
    assert_eq!((report.turns_ingested, report.failed), (2, 0), "{report:?}");
    assert_eq!((again.turns_ingested, again.skipped), (0, 1), "{again:?}");
    assert_eq!(*memory.0.lock().unwrap(), 0);
    // When: the owner-memory digest runs: one engine turn carries both.
    let digest = ferryx_hub::supervisor::owner_memory::digest_if_due(
        &pool,
        memory.as_ref(),
        Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap(),
        ferryx_hub::supervisor::owner_memory::DigestPolicy::default(),
    )
    .await
    .unwrap();
    assert_eq!((digest.ran, digest.items), (true, 2), "{digest:?}");
    assert_eq!(*memory.0.lock().unwrap(), 1);
}

#[derive(Default)]
struct CountingMemory(Mutex<usize>);

#[async_trait]
impl OwnerMemory for CountingMemory {
    async fn memory_request(&self, _name: &str, _data: Value) -> Result<Value, MemoryRequestError> {
        Ok(json!({}))
    }

    async fn ingest_owner_text(
        &self,
        _source: &str,
        _text: &str,
    ) -> Result<IngestOutcome, SupervisorFault> {
        *self.0.lock().unwrap() += 1;
        Ok(IngestOutcome::Learned {
            reply: r#"{"memories": []}"#.into(),
        })
    }
}

#[tokio::test]
async fn the_daily_token_cap_stops_passes_until_tomorrow() {
    // Given: a UTC-day cap already reached by a known-usage call.
    let pool = store().await;
    sqlx::query("INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, input_tokens, output_tokens, outcome, ms, created_at) VALUES(?, 'owner_ingest', 1, 10, 1, 'ok', 1, ?)")
        .bind(OMO_MEMORY_CAUSE).bind("2026-11-27T12:00:00Z").execute(&pool).await.unwrap();
    let today = Utc.with_ymd_and_hms(2026, 11, 27, 13, 0, 0).unwrap();
    // When: the breaker evaluates the exhausted day, then the next UTC day.
    let reached = daily_tokens(&pool, today, 10).await.unwrap();
    let tomorrow = daily_tokens(
        &pool,
        Utc.with_ymd_and_hms(2026, 11, 28, 0, 0, 0).unwrap(),
        10,
    )
    .await
    .unwrap();
    // Then: it holds today and opens only on the next UTC day.
    assert!(reached.reached);
    assert_eq!(reached.input_tokens, 10);
    assert!(!tomorrow.reached);
}

#[tokio::test]
async fn unknown_daily_token_counts_reach_the_cap() {
    // Given: an OMO engine call with unknown input usage on the current day.
    let pool = store().await;
    sqlx::query("INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at) VALUES(?, 'owner_ingest', 1, 'MHC_PROVIDER', 1, ?)")
        .bind(OMO_MEMORY_CAUSE).bind("2026-11-27T12:00:00Z").execute(&pool).await.unwrap();
    // When: daily usage is counted.
    let status = daily_tokens(
        &pool,
        Utc.with_ymd_and_hms(2026, 11, 27, 13, 0, 0).unwrap(),
        2_000_000,
    )
    .await
    .unwrap();
    // Then: unknown usage closes the breaker.
    assert!(status.reached);
    assert_eq!(status.unknown_calls, 1);
}

#[tokio::test]
async fn compaction_refusal_does_not_trip_daily_token_breaker_while_unknown_ok_trips_it() {
    // Given: a compaction refusal (admission refused, no tokens billed) followed by a successful retry.
    let pool = store().await;
    sqlx::query("INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at) VALUES(?, 'owner_ingest', 1, 'MHC_PROTOCOL', 1, ?)")
        .bind(OMO_MEMORY_CAUSE).bind("2026-11-27T12:00:00Z").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, input_tokens, output_tokens, outcome, ms, created_at) VALUES(?, 'owner_ingest', 1, 50, 10, 'ok', 1, ?)")
        .bind(OMO_MEMORY_CAUSE).bind("2026-11-27T12:01:00Z").execute(&pool).await.unwrap();
    let today = Utc.with_ymd_and_hms(2026, 11, 27, 13, 0, 0).unwrap();

    // When: daily usage is evaluated after the refusal and retry.
    let status = daily_tokens(&pool, today, 2_000_000).await.unwrap();

    // Then: the refusal does not count as unknown calls and does not trip the breaker.
    assert_eq!(status.unknown_calls, 0);
    assert_eq!(status.input_tokens, 50);
    assert!(!status.reached);

    // Given: an 'ok' call with unknown input tokens (input_tokens IS NULL).
    let ok_pool = store().await;
    sqlx::query("INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at) VALUES(?, 'owner_ingest', 1, 'ok', 1, ?)")
        .bind(OMO_MEMORY_CAUSE).bind("2026-11-27T12:02:00Z").execute(&ok_pool).await.unwrap();

    // When: daily usage is counted for the ok call with null input tokens.
    let ok_status = daily_tokens(&ok_pool, today, 2_000_000).await.unwrap();

    // Then: the ok call with null input tokens counts as unknown calls and trips the breaker.
    assert_eq!(ok_status.unknown_calls, 1);
    assert!(ok_status.reached);
}
