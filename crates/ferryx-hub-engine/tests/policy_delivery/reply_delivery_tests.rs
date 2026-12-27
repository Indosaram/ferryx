use ferryx_hub_engine::chat::reply::*;
use ferryx_hub_engine::chat::router::{Outbound, PlatformRouter};
use ferryx_hub_engine::chat::session::SessionKey;
use ferryx_hub_engine::error::{PermanentRefusal, Result};
use ferryx_hub_engine::storage::now_rfc3339;
use sqlx::SqlitePool;
use std::sync::Arc;

/// A stand-in Slack Web API whose `chat.postMessage` reports its arrival, then waits for
/// the test to release it, and answers ok or a failure.
#[cfg(feature = "hub-slack")]
#[derive(Clone)]
struct HeldSlack {
    posts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    arrived: tokio::sync::mpsc::UnboundedSender<()>,
    release: std::sync::Arc<tokio::sync::Semaphore>,
    fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(feature = "hub-slack")]
async fn held_slack_post(
    axum::extract::State(slack): axum::extract::State<HeldSlack>,
    axum::extract::Path(method): axum::extract::Path<String>,
) -> axum::Json<serde_json::Value> {
    if method != "chat.postMessage" {
        return axum::Json(serde_json::json!({"ok": true}));
    }
    slack
        .posts
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let _ = slack.arrived.send(());
    slack.release.acquire().await.unwrap().forget();
    if slack.fail.load(std::sync::atomic::Ordering::SeqCst) {
        return axum::Json(serde_json::json!({"ok": false, "error": "ratelimited"}));
    }
    axum::Json(serde_json::json!({"ok": true, "channel": "C1", "ts": "1.1"}))
}

#[cfg(feature = "hub-slack")]
async fn held_slack() -> (String, HeldSlack, tokio::sync::mpsc::UnboundedReceiver<()>) {
    let (arrived, arrivals) = tokio::sync::mpsc::unbounded_channel();
    let slack = HeldSlack {
        posts: Default::default(),
        arrived,
        release: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
        fail: Default::default(),
    };
    let app = axum::Router::new()
        .route("/{method}", axum::routing::post(held_slack_post))
        .with_state(slack.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, slack, arrivals)
}

#[cfg(feature = "hub-slack")]
async fn stored_row(pool: &SqlitePool, key: &str) -> i64 {
    sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at) VALUES(?, 'slack', 'notice', ?)")
        .bind(key).bind(now_rfc3339()).execute(pool).await.unwrap().last_insert_rowid()
}

#[cfg(feature = "hub-slack")]
const HELD_SLACK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[tokio::test]
#[cfg(feature = "hub-slack")]
async fn overlapping_deliveries_of_one_row_post_it_once() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let key = SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1").storage_key();
    let id = stored_row(&pool, &key).await;
    let (base, slack, mut arrivals) = held_slack().await;
    let first = tokio::spawn(ferryx_hub_engine::chat::slack::with_test_api(
        base.clone(),
        "xoxb-test".into(),
        {
            let (pool, key) = (pool.clone(), key.clone());
            async move { deliver_stored_posted(&pool, id, &key, "notice").await }
        },
    ));
    tokio::time::timeout(HELD_SLACK_WAIT, arrivals.recv())
        .await
        .expect("the first post reached Slack")
        .unwrap();
    // The first post is in flight: a retry pass and a direct post both leave the row alone.
    let overlapping = tokio::time::timeout(
        HELD_SLACK_WAIT,
        ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            (
                deliver_stored_posted(&pool, id, &key, "notice")
                    .await
                    .unwrap(),
                flush_pending(&pool).await.unwrap(),
            )
        }),
    )
    .await
    .expect("overlapping senders return without a second HTTP post");
    assert_eq!(overlapping, (None, 0));
    slack.release.add_permits(1);
    let posted = tokio::time::timeout(HELD_SLACK_WAIT, first)
        .await
        .expect("the first post finished")
        .unwrap()
        .unwrap();
    assert_eq!(
        posted,
        Some(PostedMessage {
            channel: "C1".into(),
            ts: Some("1.1".into())
        })
    );
    assert_eq!(slack.posts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(pending(&pool).await.unwrap().is_empty());
}

#[tokio::test]
#[cfg(feature = "hub-slack")]
async fn a_failed_post_releases_the_row_for_retry() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let key = SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1").storage_key();
    let id = stored_row(&pool, &key).await;
    let (base, slack, _arrivals) = held_slack().await;
    slack.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    slack.release.add_permits(2);
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert!(deliver_stored_posted(&pool, id, &key, "notice")
            .await
            .is_err());
        let claimed: bool =
            sqlx::query_scalar("SELECT send_claim IS NOT NULL FROM chat_outbox WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!claimed);
        assert_eq!(pending(&pool).await.unwrap().len(), 1);
        slack.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(deliver_stored_posted(&pool, id, &key, "notice")
            .await
            .unwrap()
            .is_some());
    })
    .await;
    assert_eq!(slack.posts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(pending(&pool).await.unwrap().is_empty());
}

#[tokio::test]
#[cfg(feature = "hub-slack")]
async fn http_delivery_receipt_binds_owner_feedback_to_new_inbox_items() {
    use ferryx_hub_engine::owner_alert::{alert_report, PendingAlert};
    use ferryx_hub_engine::report_gate::{queue, Decision};
    for source in ["mail", "kakao", "imessage"] {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1").storage_key();
        let alert = PendingAlert {
            item_id: "first".into(),
            source: source.into(),
            author: Some("Service <notify@example.com>".into()),
            title: Some("Your code 483920 for sign-in".into()),
            snippet: "Your code 483920 for sign-in".into(),
            link: None,
            room_type: Some("DirectChat".into()),
            ..Default::default()
        };
        let prefilter = ferryx_hub_engine::inbox_prefilter::PrefilterRules::default();
        // One brief for every source: only mail reads it, and a mail brief that names an
        // action keeps this conversation a live alert rather than a digest line.
        let brief = ferryx_hub_engine::mail_brief::Brief {
            summary: "a sign-in code".into(),
            action: Some("use the code".into()),
        };
        let report = alert_report(&alert, Some(&brief), &prefilter);
        let (decision, id) = queue(&pool, &key, &report, false).await.unwrap();
        assert_eq!(decision, Decision::Sent);
        let (base, slack, _arrivals) = held_slack().await;
        slack.release.add_permits(1);
        let posted = tokio::time::timeout(
            HELD_SLACK_WAIT,
            ferryx_hub_engine::chat::slack::with_test_api(
                base,
                "xoxb-test".into(),
                deliver_stored_posted(&pool, id.unwrap(), &key, &report.body),
            ),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        ferryx_hub_engine::report_feedback::posted_from_outbox(&pool, id.unwrap(), &posted)
            .await
            .unwrap();
        assert_eq!(slack.posts.load(std::sync::atomic::Ordering::SeqCst), 1);
        ferryx_hub_engine::report_feedback::handle_owner_message(
            &pool,
            &ferryx_hub_engine::judge::Judge::forced("mute_kind"),
            "slack",
            &posted.channel,
            posted.ts.as_deref(),
            "이거 그만 보내",
        )
        .await
        .unwrap()
        .unwrap();
        let next = PendingAlert {
            item_id: "second".into(),
            title: Some("Your code 791362 for sign-in".into()),
            ..alert.clone()
        };
        assert_eq!(
            queue(
                &pool,
                &key,
                &alert_report(&next, Some(&brief), &prefilter),
                false
            )
            .await
            .unwrap()
            .0,
            Decision::Muted
        );
        let unrelated = PendingAlert {
            item_id: "payment".into(),
            title: Some("Payment approval required".into()),
            ..alert
        };
        assert_eq!(
            queue(
                &pool,
                &key,
                &alert_report(&unrelated, Some(&brief), &prefilter),
                false
            )
            .await
            .unwrap()
            .0,
            Decision::Sent
        );
        ferryx_hub_engine::report_feedback::handle_owner_message(
            &pool,
            &ferryx_hub_engine::judge::Judge::forced("send_kind"),
            "slack",
            &posted.channel,
            posted.ts.as_deref(),
            "이건 다시 보내",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            queue(
                &pool,
                &key,
                &alert_report(&next, Some(&brief), &prefilter),
                false
            )
            .await
            .unwrap()
            .0,
            Decision::Sent
        );
    }
}

/// A gated owner answer (the shape `slack_turn` queues) long and formatted enough to need
/// several Slack messages.
#[cfg(feature = "hub-slack")]
async fn queued_answer(pool: &SqlitePool, key: &str) -> (i64, String) {
    let lines: Vec<String> = (0..400)
        .map(|i| format!("{i}번째 항목을 확인했습니다."))
        .collect();
    let body = format!(
        "**완료** 자세한 내용은 [문서](https://x.y)를 보세요.\n{}",
        lines.join("\n")
    );
    let mut report = ferryx_hub_engine::report_gate::Report::new(
        "answer",
        "slack_turn",
        "turn:answer",
        ferryx_hub_engine::report_gate::Salience::Result,
        &body,
    );
    report.reply_to_owner = true;
    let (decision, id) = ferryx_hub_engine::report_gate::queue(pool, key, &report, false)
        .await
        .unwrap();
    assert_eq!(decision, ferryx_hub_engine::report_gate::Decision::Sent);
    (id.unwrap(), body)
}

#[cfg(feature = "hub-slack")]
fn chunk_posts(calls: &ferryx_hub_engine::chat::slack_web::mock::Calls) -> Vec<serde_json::Value> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .map(|(_, body)| body.clone())
        .collect()
}

#[cfg(feature = "hub-slack")]
fn ok_post(ts: &str) -> serde_json::Value {
    serde_json::json!({"ok": true, "channel": "C1", "ts": ts})
}

#[tokio::test]
#[cfg(feature = "hub-slack")]
async fn a_gated_answer_posts_as_rendered_mrkdwn_chunks() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let key = SessionKey::new("slack", None::<String>, "C1", Some("100.1"), "owner").storage_key();
    let (id, body) = queued_answer(&pool, &key).await;
    let expected = ferryx_hub_engine::chat::mrkdwn::render(&body);
    assert!(expected.len() > 1, "the fixture must need several messages");
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;
    let posted = ferryx_hub_engine::chat::slack::with_test_api(
        base,
        "xoxb-test".into(),
        deliver_stored_posted(&pool, id, &key, &body),
    )
    .await
    .unwrap()
    .unwrap();
    let posts = chunk_posts(&calls);
    let texts: Vec<&str> = posts
        .iter()
        .map(|post| post["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, expected);
    assert!(
        texts[0].starts_with("*완료* 자세한 내용은 <https://x.y|문서>"),
        "{}",
        texts[0]
    );
    assert!(texts
        .iter()
        .all(|text| text.len() <= ferryx_hub_engine::chat::mrkdwn::MESSAGE_LIMIT));
    assert!(posts
        .iter()
        .all(|post| post["channel"] == "C1" && post["thread_ts"] == "100.1"));
    // The receipt names the first message, the one an owner reply or reaction points at.
    assert_eq!(posted.ts.as_deref(), Some("1700000000.000001"));
    let status = ferryx_hub_engine::control::report_status_reply(&pool, id).await;
    assert_eq!(status["delivery"], "delivered");
    assert_eq!(status["ts"], "1700000000.000001");
    assert_eq!(status["chunks_posted"], expected.len());
    assert_eq!(status["chunks_total"], expected.len());
}

#[tokio::test]
#[cfg(feature = "hub-slack")]
async fn a_rejected_later_chunk_resumes_without_reposting_earlier_chunks() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let key = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
    let (id, body) = queued_answer(&pool, &key).await;
    let expected = ferryx_hub_engine::chat::mrkdwn::render(&body);
    assert!(expected.len() >= 3);
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve_scripted(
        "B1",
        vec![(
            "chat.postMessage",
            vec![
                ok_post("1.1"),
                ok_post("1.2"),
                serde_json::json!({"ok": false, "error": "ratelimited"}),
                ok_post("1.3"),
            ],
        )],
    )
    .await;
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        // Slack refused the third chunk: certainly not posted, so the row stays retryable.
        assert!(deliver_stored_posted(&pool, id, &key, &body).await.is_err());
        let status = ferryx_hub_engine::control::report_status_reply(&pool, id).await;
        assert_eq!(status["delivery"], "pending");
        assert_eq!(status["chunks_posted"], 2);
        assert_eq!(status["ts"], "1.1");
        let retried = deliver_stored_posted(&pool, id, &key, &body)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retried,
            PostedMessage {
                channel: "C1".into(),
                ts: Some("1.1".into())
            }
        );
    })
    .await;
    let texts: Vec<String> = chunk_posts(&calls)
        .iter()
        .map(|post| post["text"].as_str().unwrap().to_owned())
        .collect();
    // Chunks 0 and 1 once, chunk 2 twice (refused, then posted), the rest once.
    let mut want = expected[..3].to_vec();
    want.extend_from_slice(&expected[2..]);
    assert_eq!(texts, want);
    let status = ferryx_hub_engine::control::report_status_reply(&pool, id).await;
    assert_eq!(status["delivery"], "delivered");
    assert_eq!(status["chunks_posted"], expected.len());
    assert!(pending(&pool).await.unwrap().is_empty());
}

#[tokio::test]
#[cfg(feature = "hub-slack")]
async fn a_mute_after_partial_delivery_blocks_remaining_chunks() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let key = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
    let (id, body) = queued_answer(&pool, &key).await;
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve_scripted(
        "B1",
        vec![(
            "chat.postMessage",
            vec![
                ok_post("1.1"),
                serde_json::json!({"ok":false,"error":"ratelimited"}),
            ],
        )],
    )
    .await;
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert!(deliver_stored_posted(&pool, id, &key, &body).await.is_err());
        let scope = ferryx_hub_engine::report_rules::scope_from_alert(
            "slack_turn",
            None,
            None,
            Some("turn:answer"),
        );
        ferryx_hub_engine::report_rules::record(
            &pool,
            &scope,
            ferryx_hub_engine::report_rules::Effect::Mute,
            "stop",
            None,
        )
        .await
        .unwrap();
        assert!(deliver_stored_posted(&pool, id, &key, &body)
            .await
            .unwrap()
            .is_none());
    })
    .await;
    assert_eq!(chunk_posts(&calls).len(), 2);
}

#[tokio::test]
#[cfg(feature = "hub-slack")]
async fn an_ambiguous_post_is_held_uncertain_and_never_retried() {
    for ambiguous in [
        serde_json::json!({"ok": false, "error": "internal_error"}),
        serde_json::json!({"unexpected": true}),
    ] {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
        let (id, body) = queued_answer(&pool, &key).await;
        let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve_scripted(
            "B1",
            vec![(
                "chat.postMessage",
                vec![ok_post("1.1"), ambiguous, ok_post("1.2")],
            )],
        )
        .await;
        ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            assert!(deliver_stored_posted(&pool, id, &key, &body).await.is_err());
            // Every automatic sender leaves the uncertain row alone.
            assert_eq!(flush_pending(&pool).await.unwrap(), 0);
            assert_eq!(
                flush_stale(&pool, chrono::Duration::zero(), chrono::Duration::days(1))
                    .await
                    .unwrap(),
                0
            );
            assert!(deliver_stored_posted(&pool, id, &key, &body)
                .await
                .unwrap()
                .is_none());
        })
        .await;
        assert_eq!(chunk_posts(&calls).len(), 2, "no chunk was posted again");
        let status = ferryx_hub_engine::control::report_status_reply(&pool, id).await;
        assert_eq!(status["delivery"], "uncertain");
        assert_eq!(status["chunks_posted"], 1);
        assert_eq!(status["ts"], "1.1");
        assert!(status["uncertain_since"].is_string());
    }
}

#[tokio::test]
#[cfg(feature = "hub-slack")]
async fn a_refused_connection_never_reached_slack_and_stays_retryable() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let key = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
    let id = stored_row(&pool, &key).await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    drop(listener);
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert!(deliver_stored_posted(&pool, id, &key, "notice")
            .await
            .is_err());
    })
    .await;
    let status = ferryx_hub_engine::control::report_status_reply(&pool, id).await;
    assert_eq!(status["delivery"], "pending");
    let (claimed, inflight): (Option<String>, Option<i64>) =
        sqlx::query_as("SELECT send_claim, send_inflight FROM chat_outbox WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((claimed, inflight), (None, None));
}

#[tokio::test]
#[cfg(feature = "hub-slack")]
async fn posted_chunk_with_lost_bookkeeping_is_not_reposted() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let key = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
    let (id, body) = queued_answer(&pool, &key).await;
    // Fail only the post's bookkeeping, not the uncertainty write.
    sqlx::query("CREATE TRIGGER lose_chunk_bookkeeping BEFORE UPDATE OF send_chunks_done ON chat_outbox
        WHEN NEW.send_chunks_done > OLD.send_chunks_done BEGIN SELECT RAISE(FAIL, 'lost bookkeeping'); END")
        .execute(&pool).await.unwrap();
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert!(deliver_stored_posted(&pool, id, &key, &body).await.is_err());
        let state: (Option<String>, Option<i64>, i64, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT send_claim, send_inflight, send_chunks_done, posted_ts, send_uncertain_at FROM chat_outbox WHERE id = ?")
            .bind(id).fetch_one(&pool).await.unwrap();
        assert!(state.0.is_some());
        assert_eq!(state.1, Some(0));
        assert_eq!(state.2, 0);
        assert_eq!(state.3, None); // Receipt and progress rolled back together.
        assert!(state.4.is_some());
        assert!(deliver_stored_posted(&pool, id, &key, &body).await.unwrap().is_none());
    }).await;
    assert_eq!(chunk_posts(&calls).len(), 1);
    let unfinished: bool =
        sqlx::query_scalar("SELECT delivered_at IS NULL FROM chat_outbox WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(unfinished);
}

#[tokio::test]
async fn a_sender_that_died_mid_post_leaves_the_row_uncertain() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let key =
        SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
    let id = sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at) VALUES(?, 'slack', 'notice', ?)")
        .bind(&key).bind(now_rfc3339()).execute(&pool).await.unwrap().last_insert_rowid();
    let expired = (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339();
    sqlx::query("UPDATE chat_outbox SET send_claim = 'gone', send_claim_until = ?, send_inflight = 0 WHERE id = ?")
        .bind(&expired).bind(id).execute(&pool).await.unwrap();
    // The lease expired, but the chunk it was posting has no recorded outcome.
    assert!(deliver_stored_posted(&pool, id, &key, "notice")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        ferryx_hub_engine::control::report_status_reply(&pool, id).await["delivery"],
        "uncertain"
    );
    let dated_by_the_attempt: bool = sqlx::query_scalar(
        "SELECT julianday(send_uncertain_at) < julianday(?) FROM chat_outbox WHERE id = ?",
    )
    .bind(&expired)
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(dated_by_the_attempt);
}
