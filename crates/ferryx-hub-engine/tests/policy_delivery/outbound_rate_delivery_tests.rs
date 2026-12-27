use chrono::{DateTime, Duration, Utc};
use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::outbound_rate::*;
use ferryx_hub_engine::running_bot::BotSlot;
use sqlx::SqlitePool;
use std::sync::Arc;
use std::sync::Mutex;

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
}

#[cfg(feature = "hub-slack")]
mod transport {
    use super::*;
    use ferryx_hub_engine::chat::slack_web::mock;

    const CHANNEL: &str = "C-RATE-CAP-8";

    fn posts(calls: &mock::Calls) -> Vec<serde_json::Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.postMessage")
            .map(|(_, body)| body.clone())
            .collect()
    }

    fn text_of(body: &serde_json::Value) -> &str {
        body["text"].as_str().unwrap_or_default()
    }

    #[tokio::test]
    async fn forty_posts_in_a_minute_send_twelve_then_one_collapse_line_after_the_window() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let clock = Arc::new(Mutex::new(at(0)));
        let cap = Arc::new(RateCap {
            pool: pool.clone(),
            clock: Clock::Manual(clock.clone()),
        });
        let (base, calls) = mock::serve("B1").await;
        let flushed = ferryx_hub_engine::chat::slack::with_test_api(
            base,
            "xoxb-test".into(),
            TEST_CAP.scope(cap.clone(), async {
                let post = |text: String| {
                    ferryx_hub_engine::chat::slack::call_method(
                        "chat.postMessage",
                        serde_json::json!({"channel": CHANNEL, "text": text}),
                    )
                };
                for i in 0..40 {
                    *clock.lock().unwrap() = at(i * 3 / 2);
                    assert!(post(format!("cron line {i}\n인증번호 483920 detail")).await.unwrap());
                    if i == 20 {
                        assert!(ferryx_hub_engine::chat::slack::call_method("chat.postMessage", serde_json::json!({
                            "channel": CHANNEL, "text": "Approval needed: deploy",
                            "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "Approve deploy?"}}],
                        })).await.unwrap());
                        assert!(keep(post("holding line under flood".into())).await.unwrap());
                        ferryx_hub_engine::chat::slack::call_method("chat.update", serde_json::json!({
                            "channel": CHANNEL, "ts": "1800000000.000001", "text": "edited under flood",
                        })).await.unwrap();
                    }
                }
                note_owner_message("slack", CHANNEL, None, "1800000060.000200");
                assert!(post("reply to the owner within 60 s".into()).await.unwrap());
                *clock.lock().unwrap() = at(5 * 60);
                assert_eq!(cap.flush_due(post_collapse).await.unwrap(), 0, "the window is still full");
                *clock.lock().unwrap() = at(11 * 60);
                let flushed = cap.flush_due(post_collapse).await.unwrap();
                assert_eq!(cap.flush_due(post_collapse).await.unwrap(), 0, "held posts collapse once");
                flushed
            }),
        )
        .await;
        assert_eq!(flushed, 1);
        let posts = posts(&calls);
        for body in &posts {
            eprintln!("posted: {}", text_of(body).replace('\n', " | "));
        }
        let plain: Vec<&str> = posts
            .iter()
            .map(text_of)
            .filter(|text| text.starts_with("cron line"))
            .collect();
        assert_eq!(plain.len(), 12, "{plain:?}");
        assert!(
            posts.iter().any(|body| body.get("blocks").is_some()),
            "the approval card was sent"
        );
        assert!(posts
            .iter()
            .any(|body| text_of(body) == "holding line under flood"));
        assert!(posts
            .iter()
            .any(|body| text_of(body) == "reply to the owner within 60 s"));
        assert!(calls
            .lock()
            .unwrap()
            .iter()
            .any(|(method, _)| method == "chat.update"));
        let collapse = text_of(posts.last().unwrap());
        assert!(collapse.starts_with("28개 메시지를 묶었어요"), "{collapse}");
        assert!(collapse.contains("- cron line 12"), "{collapse}");
        assert!(collapse.contains("- cron line 16"), "{collapse}");
        assert!(!collapse.contains("cron line 17"), "{collapse}");
        assert!(!collapse.contains("483920"), "{collapse}");
        assert_eq!(posts.len(), 12 + 1 + 1 + 1 + 1);
        let (held, unflushed, raw): (i64, i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), SUM(flushed_at IS NULL), SUM(text LIKE '%483920%') FROM outbound_overflow",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (held, unflushed, raw),
            (28, 0, 0),
            "held rows are stored redacted and flushed"
        );
    }

    #[tokio::test]
    async fn an_owner_answer_after_the_grace_posts_under_a_flood() {
        use ferryx_hub_engine::chat::slack::deliver_omo_chunks;
        const OWNER_CHANNEL: &str = "C-RATE-CAP-8-OWNER";
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let clock = Arc::new(Mutex::new(at(0)));
        let cap = Arc::new(RateCap {
            pool: pool.clone(),
            clock: Clock::Manual(clock.clone()),
        });
        let (base, calls) = mock::serve("B1").await;
        let (answer, held) = ferryx_hub_engine::chat::slack::with_test_api(
            base,
            "xoxb-test".into(),
            TEST_CAP.scope(cap.clone(), async {
                note_owner_message("slack", OWNER_CHANNEL, None, "1800000000.000100");
                for i in 0..12 {
                    *clock.lock().unwrap() = at(i);
                    ferryx_hub_engine::chat::slack::call_method(
                        "chat.postMessage",
                        serde_json::json!({"channel": OWNER_CHANNEL, "text": format!("cron {i}")}),
                    )
                    .await
                    .unwrap();
                }
                *clock.lock().unwrap() = at(61);
                let held = deliver_omo_chunks(OWNER_CHANNEL, None, "cron 12")
                    .await
                    .unwrap();
                let answer = ferryx_hub_engine::chat::slack::deliver_omo(
                    OWNER_CHANNEL,
                    None,
                    "continuation answer 61 s later",
                )
                .await
                .unwrap();
                (answer, held)
            }),
        )
        .await;
        assert!(!held, "a held chunk is not reported as delivered");
        assert!(answer);
        let posts = posts(&calls);
        assert!(posts
            .iter()
            .any(|body| text_of(body) == "continuation answer 61 s later"));
        assert!(!posts.iter().any(|body| text_of(body) == "cron 12"));
        assert_eq!(posts.len(), 13);
        let counted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbound_sent")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            counted, 13,
            "the sent counts live in the store and survive a restart"
        );
        let restarted = RateCap {
            pool,
            clock: Clock::Manual(clock.clone()),
        };
        let conversation = Conversation {
            platform: "slack".into(),
            channel: OWNER_CHANNEL.into(),
            thread: None,
        };
        assert!(!restarted.has_room(&conversation, at(61)).await.unwrap());
    }
}
