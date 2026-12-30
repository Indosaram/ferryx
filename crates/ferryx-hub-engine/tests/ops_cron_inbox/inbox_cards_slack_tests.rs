use ferryx_hub_engine::inbox_cards::*;
use ferryx_hub_engine::storage::now_rfc3339;
use serde_json::json;
use sqlx::SqlitePool;

fn card(item: &str, author: &str, action_text: &str, action: Action) -> InboxCard {
    InboxCard {
        item_id: item.into(),
        channel_id: "C1".into(),
        author: author.into(),
        title: "notes".into(),
        link: Some("https://example.com/item".into()),
        proposed_action: action_text.into(),
        action,
        lead: "lead-session".into(),
    }
}

async fn seed(pool: &SqlitePool, id: &str, author: &str) {
    sqlx::query(
        "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, link, received_at, raw_hash, collected_at)
         VALUES(?, 'mail', ?, ?, 'notes', 'body', 'https://example.com/item', ?, ?, ?)",
    )
    .bind(id)
    .bind(id)
    .bind(author)
    .bind(now_rfc3339())
    .bind(id)
    .bind(now_rfc3339())
    .execute(pool)
    .await
    .unwrap();
}

#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_failed_card_post_keeps_its_buttons_for_retry() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let card = card(
        "retry-card",
        "bob@example.com",
        "draft summary",
        Action::Draft,
    );
    let ask = Ask {
        command: card.proposed_action.clone(),
        reason: "요약 초안을 승인해주세요.".into(),
        proposal_id: 1,
        allow_always: true,
    };
    let report = card_report(&card, &ask);
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve_scripted(
        "UBOT",
        vec![(
            "chat.postMessage",
            vec![
                json!({"ok":false,"error":"service_unavailable"}),
                json!({"ok":true,"channel":"D1","ts":"100.2"}),
            ],
        )],
    )
    .await;
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert_eq!(
            post_slack(&pool, "D1", &report, &ask, false).await.unwrap(),
            ferryx_hub_engine::report_gate::Decision::Sent
        );
        assert_eq!(
            ferryx_hub_engine::chat::reply::pending(&pool)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            ferryx_hub_engine::chat::reply::flush_pending(&pool)
                .await
                .unwrap(),
            1
        );
    })
    .await;
    assert!(ferryx_hub_engine::chat::reply::pending(&pool)
        .await
        .unwrap()
        .is_empty());
    let calls = calls.lock().unwrap();
    let posts: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .collect();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].1["blocks"], posts[1].1["blocks"]);
    assert_eq!(
        posts[1].1["blocks"][2]["elements"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        posts[1].1["blocks"][2]["elements"][0]["value"],
        "omon:inbox:1:once"
    );
}

async fn seed_bot_decision(pool: &SqlitePool, id: &str, author: &str, action_text: &str) {
    seed(pool, id, author).await;
    sqlx::query(
        "INSERT INTO inbox_decisions(item_id, class, reason, proposed_action, status, decided_at)
         VALUES(?, 'bot', 'bot_can_handle', ?, 'proposed', ?)",
    )
    .bind(id)
    .bind(action_text)
    .bind(now_rfc3339())
    .execute(pool)
    .await
    .unwrap();
}

#[cfg(feature = "hub-slack")]
fn lead_key() -> String {
    ferryx_hub_engine::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "D1",
        None::<String>,
        "UOWNER",
    )
    .storage_key()
}

#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_card_whose_enqueue_failed_is_presented_again_on_the_next_pass() {
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("UBOT").await;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    seed_bot_decision(
        &pool,
        "item-retry",
        "bob@example.com",
        "prepare summary note",
    )
    .await;
    sqlx::query("CREATE TRIGGER reject_outbox BEFORE INSERT ON chat_outbox BEGIN SELECT RAISE(ABORT, 'test failure'); END")
        .execute(&pool).await.unwrap();
    let lead = lead_key();
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert_eq!(
            present_ready(&pool, &Action::Draft, &lead).await.unwrap(),
            0
        );
        let (state, receipt): (String, Option<String>) = sqlx::query_as(
            "SELECT state, platform_message_id FROM action_proposals WHERE origin = 'inbox'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((state.as_str(), receipt), ("pending", None));
        sqlx::query("DROP TRIGGER reject_outbox")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            present_ready(&pool, &Action::Draft, &lead).await.unwrap(),
            1
        );
        assert_eq!(
            present_ready(&pool, &Action::Draft, &lead).await.unwrap(),
            0
        );
    })
    .await;
    let proposals: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT id, platform_message_id FROM action_proposals WHERE origin = 'inbox'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(proposals.len(), 1, "the retry reuses the same proposal row");
    assert!(proposals[0].1.as_deref().unwrap().starts_with("outbox:"));
    let calls = calls.lock().unwrap();
    let posts: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .collect();
    assert_eq!(posts.len(), 1);
    assert_eq!(
        posts[0].1["blocks"][2]["elements"][0]["value"],
        format!("omon:inbox:{}:once", proposals[0].0)
    );
}

#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn the_posted_card_button_approves_its_proposal_through_the_slack_frame() {
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("UBOT").await;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    seed_bot_decision(
        &pool,
        "item-e2e",
        "bob@example.com",
        "reply to bob@example.com",
    )
    .await;
    let lead = lead_key();
    let control = ferryx_hub_engine::agent_control::RecordingControl::default();
    let router = ferryx_hub_engine::chat::router::ProfileRouter::new(vec![]);
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert_eq!(
            present_ready(&pool, &Action::Draft, &lead).await.unwrap(),
            1
        );
        let blocks = {
            let calls = calls.lock().unwrap();
            calls
                .iter()
                .find(|(method, _)| method == "chat.postMessage")
                .unwrap()
                .1["blocks"]
                .clone()
        };
        let elements = blocks[2]["elements"].as_array().unwrap();
        // A tainted outward send offers no "always" button.
        assert_eq!(elements.len(), 2);
        let value = elements[0]["value"].as_str().unwrap().to_owned();
        let frame = |user: &str| {
            json!({"envelope_id": "e1", "type": "interactive", "payload": {
            "type": "block_actions", "user": {"id": user}, "channel": {"id": "D1"},
            "container": {"message_ts": "1700000000.000000"},
            "message": {"ts": "1700000000.000000", "blocks": blocks},
            "actions": [{"action_id": value, "value": value}]}})
            .to_string()
        };
        for user in ["USTRANGER", "UOWNER", "UOWNER"] {
            ferryx_hub_engine::chat::slack::apply_frame_with(
                &frame(user),
                "UOWNER",
                "meta",
                &router,
                &control,
                Some(&pool),
                None,
            )
            .await
            .unwrap();
        }
    })
    .await;
    assert!(
        control.ops().is_empty(),
        "an inbox approval never reaches a pane"
    );
    let state: String =
        sqlx::query_scalar("SELECT state FROM action_proposals WHERE origin = 'inbox'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "approved");
    let events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM lane_events WHERE kind = 'action_loop' AND lead_session_key = ?",
    )
    .bind(&lead)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(events, 1, "a replayed click hands the item over once");
    let calls = calls.lock().unwrap();
    let updates = calls
        .iter()
        .filter(|(method, _)| method == "chat.update")
        .count();
    let ephemerals = calls
        .iter()
        .filter(|(method, _)| method == "chat.postEphemeral")
        .count();
    assert_eq!(updates, 1);
    assert_eq!(
        ephemerals, 2,
        "the stranger and the replay are told privately"
    );
}

/// The buttons go only to the owner's DM: a lead in a shared channel gets a pointer to the app
/// or the DM, and the proposal stays open there.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_lead_in_a_shared_channel_gets_a_pointer_without_buttons() {
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("UBOT").await;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    seed_bot_decision(
        &pool,
        "item-shared",
        "bob@example.com",
        "prepare summary note",
    )
    .await;
    let lead = ferryx_hub_engine::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "C1",
        None::<String>,
        "UOWNER",
    )
    .storage_key();
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert_eq!(
            present_ready(&pool, &Action::Draft, &lead).await.unwrap(),
            1
        );
    })
    .await;
    let state: String =
        sqlx::query_scalar("SELECT state FROM action_proposals WHERE origin = 'inbox'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "pending", "the proposal stays open for the app");
    let calls = calls.lock().unwrap();
    let posts: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .collect();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1["channel"], "C1");
    assert!(
        !posts[0].1.to_string().contains("omon:inbox:"),
        "no approval button in a shared channel: {}",
        posts[0].1
    );
}

#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn a_draft_posts_one_slack_approval_card() {
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("UBOT").await;
    let asks = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = asks.clone();
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async move {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        seed(&pool, "item-slack", "bob@example.com").await;
        let outcome = evaluate_with_ledger(
            &pool,
            &card(
                "item-slack",
                "bob@example.com",
                "prepare summary note",
                Action::Draft,
            ),
            || async {
                panic!("the card is the ask");
            },
            |ask| record.lock().unwrap().push(ask),
            true,
        )
        .await
        .unwrap();
        assert_eq!(outcome, CardOutcome::Asked);
        let ask = record.lock().unwrap()[0].clone();
        let report = card_report(&card("item-slack", "bob@example.com",
            "prepare summary note", Action::Draft), &ask);
        assert_eq!(post_slack(&pool, "D1", &report, &ask, false).await.unwrap(),
            ferryx_hub_engine::report_gate::Decision::Sent);
        assert_eq!(post_slack(&pool, "D1", &report, &ask, false).await.unwrap(),
            ferryx_hub_engine::report_gate::Decision::Duplicate);
        let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox WHERE delivered_at IS NOT NULL AND posted_ts IS NOT NULL AND blocks_json IS NOT NULL")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(receipts, 1);
    })
    .await;
    let calls = calls.lock().unwrap();
    let posted: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .collect();
    assert_eq!(posted.len(), 1);
    assert!(posted[0].1["blocks"].as_array().is_some());
    assert!(posted[0].1["text"]
        .as_str()
        .unwrap()
        .contains("effect: draft"));
}
