use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::outbound_redact::*;
use ferryx_hub_engine::storage::WriteTx;
use regex::{Captures, Regex};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::ops::Range;
use std::sync::LazyLock;

#[cfg(feature = "hub-slack")]
mod transport {
    use ferryx_hub_engine::chat::session::SessionKey;
    use ferryx_hub_engine::chat::slack_web::mock;

    /// The `text` and `blocks` of every post and edit the mock Slack received.
    fn posted_texts(calls: &mock::Calls) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.postMessage" || method == "chat.update")
            .map(|(_, body)| format!("{} {}", body["text"], body["blocks"]))
            .collect()
    }

    fn assert_masked(bodies: &[String]) {
        assert!(!bodies.is_empty());
        let six_digits = regex::Regex::new(r"[0-9]{6}").unwrap();
        for body in bodies {
            eprintln!("captured slack body: {body}");
            assert!(body.contains("[redacted]"), "{body}");
            assert!(!body.contains("483920"), "{body}");
            assert!(!body.contains("sgq3Lap"), "{body}");
            assert!(!six_digits.is_match(body), "{body}");
        }
    }

    #[tokio::test]
    async fn post_json_and_update_send_masked_bodies() {
        let (base, calls) = mock::serve("B1").await;
        ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            ferryx_hub_engine::chat::slack_web::post_message("C1", "인증번호 483920 입력")
                .await
                .unwrap();
            ferryx_hub_engine::chat::slack_web::update_message(
                "C1",
                "1700000000.000001",
                "password: sgq3Lap!v",
            )
            .await
            .unwrap();
        })
        .await;
        assert_masked(&posted_texts(&calls));
    }

    #[tokio::test]
    async fn slack_call_sends_masked_text_and_blocks() {
        let (base, calls) = mock::serve("B1").await;
        ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            assert!(ferryx_hub_engine::chat::slack::call_method("chat.postMessage", serde_json::json!({
                "channel": "C1", "text": "Slack 확인 코드 483920",
                "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "보안코드 483920"}}],
            })).await.unwrap());
        }).await;
        assert_masked(&posted_texts(&calls));
    }

    #[tokio::test]
    async fn an_outbox_row_is_stored_and_drained_masked() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner");
        let (base, calls) = mock::serve("B1").await;
        let posted = ferryx_hub_engine::chat::slack::with_test_api(
            base,
            "xoxb-test".into(),
            ferryx_hub_engine::chat::reply::queue_and_post(
                &pool,
                &session,
                "메일: 인증번호 483920 (Atlassian)",
            ),
        )
        .await
        .unwrap();
        assert!(posted.is_some());
        let stored: String = sqlx::query_scalar("SELECT text FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        eprintln!("stored outbox text: {stored}");
        assert_eq!(stored, "메일: 인증번호 [redacted] (Atlassian)");
        assert_masked(&posted_texts(&calls));
    }

    /// A row written before redaction existed (or by a path that skipped it) is still cut
    /// into masked chunks, and the stored chunk JSON a retry replays holds no raw value.
    #[tokio::test]
    async fn a_raw_stored_row_is_chunked_and_posted_masked() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner");
        let key = session.storage_key();
        let raw = "임시 비밀번호가 3786349로 발급되었습니다";
        let id = sqlx::query(
            "INSERT INTO chat_outbox(session_key, platform, text, created_at)
             VALUES(?, 'slack', ?, ?)",
        )
        .bind(&key)
        .bind(raw)
        .bind(ferryx_hub_engine::storage::now_rfc3339())
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let (base, calls) = mock::serve("B1").await;
        let delivered = ferryx_hub_engine::chat::slack::with_test_api(
            base,
            "xoxb-test".into(),
            ferryx_hub_engine::chat::reply::deliver_stored(&pool, id, &key, raw),
        )
        .await
        .unwrap();
        assert!(delivered);
        let chunks: String =
            sqlx::query_scalar("SELECT send_chunks_json FROM chat_outbox WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        eprintln!("stored chunk json: {chunks}");
        assert!(
            chunks.contains("[redacted]") && !chunks.contains("3786349"),
            "{chunks}"
        );
        assert_masked(&posted_texts(&calls));
    }
}
