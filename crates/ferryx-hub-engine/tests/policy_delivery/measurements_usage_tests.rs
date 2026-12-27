use chrono::{DateTime, Utc};
use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::storage;
use ferryx_hub_engine::storage::now_rfc3339;
use ferryx_hub_engine::supervisor::measurements::*;
use serde_json::{json, Map, Value};
use sqlx::SqlitePool;

async fn pool() -> SqlitePool {
    storage::memory().await.expect("memory migrations apply")
}

/// Learning is measured per day: owner-memory engine turns and the memory rows they (or the
/// deterministic paths) stored; another role's calls and another day's rows do not count.
#[tokio::test]
async fn rollup_counts_owner_memory_turns_and_stored_memories() {
    let pool = pool().await;
    let day = "2026-11-27";
    for (role, at) in [
        ("owner_ingest", format!("{day}T01:00:00+00:00")),
        ("owner_ingest", format!("{day}T02:00:00+00:00")),
        ("decision", format!("{day}T03:00:00+00:00")),
        ("owner_ingest", "2026-11-26T03:00:00+00:00".to_owned()),
    ] {
        sqlx::query(
            "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
             VALUES('owner_memory_digest', ?, 1, 'ok', 1, ?)",
        )
        .bind(role)
        .bind(&at)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (text, at) in [
        ("Prefers Bun", format!("{day}T04:00:00+00:00")),
        ("Kim reviews", "2026-11-26T04:00:00+00:00".to_owned()),
    ] {
        sqlx::query(
            "INSERT INTO supervisor_memory(memory_id, kind, text, source, source_ref, keywords,
                created_at, updated_at) VALUES(?, 'fact', ?, 'digest', 'd', '', ?, ?)",
        )
        .bind(ferryx_hub_engine::usage::sha256_hex(text))
        .bind(text)
        .bind(&at)
        .bind(&at)
        .execute(&pool)
        .await
        .unwrap();
    }
    let measured = rollup_day(&pool, day).await.unwrap();
    assert_eq!(
        (measured.memory_model_calls, measured.owner_memories_stored),
        (2, 1)
    );
    let summary = health_summary(&pool).await.unwrap();
    assert!(summary["days"][0].get("memory_model_calls").is_some());
}
