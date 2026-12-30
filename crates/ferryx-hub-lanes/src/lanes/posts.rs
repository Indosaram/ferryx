//! Durable lane posts. An uncertain send is not retried: the message may already
//! be in the thread, and a second copy would be a second status post.
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PostState {
    Pending,
    Sending,
    Sent,
    Uncertain,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Post {
    pub source: String,
    pub thread: Option<String>,
    pub body: String,
    pub nonce: String,
    pub state: PostState,
    pub message_id: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    Ack(String),
    Ambiguous,
    Rejected(String),
}

/// Pending and sending accept an ack, an ambiguous transport result, or a rejection.
/// Uncertain and sent stay where they are. A rejection before an ack is terminal.
pub fn apply_outcome(post: &mut Post, outcome: SendOutcome) {
    match (&post.state, outcome) {
        (PostState::Pending | PostState::Sending, SendOutcome::Ack(id)) => {
            post.state = PostState::Sent;
            post.message_id = Some(id);
            post.error = None;
        }
        (PostState::Pending | PostState::Sending, SendOutcome::Ambiguous) => {
            post.state = PostState::Uncertain;
        }
        (PostState::Pending | PostState::Sending, SendOutcome::Rejected(error)) => {
            post.state = PostState::Failed;
            post.error = Some(error);
        }
        _ => {}
    }
}

pub async fn enqueue(
    pool: &SqlitePool,
    lane_key: &str,
    thread: Option<&str>,
    source: &str,
    body: &str,
) -> Result<bool> {
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM lane_transcript WHERE lane_key = ? AND role = 'thread_post' AND json_valid(text) AND json_extract(text, '$.source') = ?",
    )
    .bind(lane_key)
    .bind(source)
    .fetch_optional(pool)
    .await?;
    if existing.is_some() {
        return Ok(false);
    }
    let post = Post {
        source: source.to_owned(),
        thread: thread.map(str::to_owned),
        body: body.chars().take(2000).collect(),
        nonce: {
            let compact = uuid::Uuid::new_v4().to_string().replace('-', "");
            compact[..25].to_owned()
        },
        state: PostState::Pending,
        message_id: None,
        error: None,
    };
    let text =
        serde_json::to_string(&post).map_err(|error| HubError::message(error.to_string()))?;
    sqlx::query(
        "INSERT INTO lane_transcript(lane_key, at, role, text) VALUES(?,?, 'thread_post', ?)",
    )
    .bind(lane_key)
    .bind(now_rfc3339())
    .bind(text)
    .execute(pool)
    .await?;
    Ok(true)
}

pub async fn store(pool: &SqlitePool, lane_key: &str, post: &Post) -> Result<()> {
    let text = serde_json::to_string(post).map_err(|error| HubError::message(error.to_string()))?;
    sqlx::query(
        "UPDATE lane_transcript SET text = ? WHERE lane_key = ? AND role = 'thread_post' AND json_valid(text) AND json_extract(text, '$.source') = ?",
    )
    .bind(text)
    .bind(lane_key)
    .bind(&post.source)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::WriteTx;

    async fn explain_details(pool: &SqlitePool, sql: &str) -> Vec<String> {
        sqlx::query_as::<_, (i64, i64, i64, String)>(&format!("EXPLAIN QUERY PLAN {sql}"))
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect()
    }

    #[tokio::test]
    async fn lane_transcript_and_events_use_0961_indexes_and_handle_malformed_rows() {
        let pool = crate::storage::memory().await.unwrap();
        // Seed malformed non-JSON thread_post rows alongside normal rows.
        sqlx::query(
            "INSERT INTO lane_transcript(lane_key, at, role, text)
             VALUES('lane-a', '2026-12-30T00:00:00+00:00', 'thread_post', '{not-json')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(enqueue(&pool, "lane-a", Some("t1"), "src-1", "hello")
            .await
            .unwrap());
        assert!(!enqueue(&pool, "lane-a", Some("t1"), "src-1", "duplicate")
            .await
            .unwrap());

        let checks = [
            (
                "posts_enqueue",
                "SELECT id FROM lane_transcript
                  WHERE lane_key = 'lane-a' AND role = 'thread_post'
                    AND json_valid(text) AND json_extract(text, '$.source') = 'src-1'",
            ),
            (
                "transcript_tail",
                "SELECT role, text FROM lane_transcript
                  WHERE lane_key = 'lane-a' ORDER BY id DESC LIMIT 10",
            ),
            (
                "lane_events_kind",
                "SELECT EXISTS(SELECT 1 FROM lane_events WHERE lane_key = 'lane-a' AND kind = 'done')",
            ),
            (
                "guest_resume",
                "SELECT id, lead_session_key, body FROM lane_events
                  WHERE kind = 'owner_reply_failed' AND delivery_reason = 'guest_resume_pending'
                    AND release_at <= '2026-12-30T00:00:00+00:00' ORDER BY id",
            ),
        ];
        for (label, sql) in checks {
            let plan = explain_details(&pool, sql).await;
            assert!(
                plan.iter().all(|line| !line.starts_with("SCAN ")
                    || line.starts_with("SCAN CONSTANT ROW")),
                "{label} performed full-table SCAN: {plan:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    #[allow(clippy::print_stdout)]
    async fn bench_10wh_lane_transcript_and_guest_resume() {
        let pool = crate::storage::memory().await.unwrap();
        let stamp = now_rfc3339();
        let mut tx = pool.begin_write().await.unwrap();
        for i in 0..10_000_i64 {
            sqlx::query(
                "INSERT INTO lane_transcript(lane_key, at, role, text)
                 VALUES(?, ?, 'assistant', 'line')",
            )
            .bind(format!("lane-{}", i % 200))
            .bind(&stamp)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at)
                 VALUES(?, 'lead', 'progress', 'body', ?)",
            )
            .bind(format!("lane-{}", i % 200))
            .bind(&stamp)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        let t0 = std::time::Instant::now();
        let added = enqueue(&pool, "lane-idle", None, "src-bench", "hello")
            .await
            .unwrap();
        let enqueue_us = t0.elapsed().as_micros();

        let t1 = std::time::Instant::now();
        let tail: Vec<(String, String)> = sqlx::query_as(
            "SELECT role, text FROM lane_transcript WHERE lane_key = 'lane-idle' ORDER BY id DESC LIMIT 10",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let tail_us = t1.elapsed().as_micros();

        let t2 = std::time::Instant::now();
        let due: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT id, lead_session_key, body FROM lane_events
              WHERE kind = 'owner_reply_failed' AND delivery_reason = 'guest_resume_pending'
                AND release_at <= ? ORDER BY id",
        )
        .bind(&stamp)
        .fetch_all(&pool)
        .await
        .unwrap();
        let guest_resume_us = t2.elapsed().as_micros();

        assert!(added);
        assert_eq!(tail.len(), 1);
        assert!(due.is_empty());
        println!(
            "10WH_BENCH hub_lanes posts_enqueue_us={enqueue_us} transcript_tail_us={tail_us} guest_resume_us={guest_resume_us}"
        );
    }
}
