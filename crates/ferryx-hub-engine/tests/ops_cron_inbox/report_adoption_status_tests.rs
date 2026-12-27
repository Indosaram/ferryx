use ferryx_hub_engine::chat::slack::{OwnMessage, SlackMessage};
use ferryx_hub_engine::report_adoption::*;
use ferryx_hub_engine::report_gate::{Report, Salience};
use ferryx_hub_engine::storage::WriteTx;
use ferryx_hub_engine::{HubError, Result};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const TS: &str = "1700000000.000100";

fn request(topic: &str) -> Request {
    Request {
        channel: "DOWNER".into(),
        ts: TS.into(),
        source: "autopilot".into(),
        topic: topic.into(),
    }
}

async fn count(pool: &SqlitePool, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn http_adoption_records_the_bots_exact_card_once_and_never_posts() {
    let original = json!([
        {"type":"section","text":{"type":"mrkdwn","text":"지원 여부를 선택해 주세요."}},
        {"type":"actions","elements":[{"type":"button","text":{"type":"plain_text","text":"Approve"},
            "action_id":"omon:btn:autopilot:apply:42","value":"omon:btn:autopilot:apply:42"}]}]);
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve_scripted("UBOT", vec![
        ("auth.test", vec![json!({"ok":true,"user_id":"UBOT","bot_id":"BBOT"})]),
        ("conversations.history", vec![json!({"ok":true,"messages":[{"type":"message","ts":TS,
            "user":"UBOT","bot_id":"BBOT","text":"지원 여부를 선택해 주세요.","blocks":original.clone()}]})]),
    ]).await;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let (first, replay, conflict) =
        ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            (
                reply(&pool, &request("card:42")).await,
                reply(&pool, &request("card:42")).await,
                reply(&pool, &request("card:other")).await,
            )
        })
        .await;

    assert_eq!(first["status"], "ok", "{first}");
    assert_eq!(first["replay"], false);
    let id = first["outbox_id"].as_i64().unwrap();
    assert_eq!(replay["outbox_id"], id);
    assert_eq!(replay["replay"], true);
    assert_eq!(conflict["code"], "conflict");
    assert_eq!(count(&pool, "chat_outbox").await, 1);

    let (text, delivered, channel, ts, blocks, platform): (String, Option<String>, Option<String>,
        Option<String>, Option<String>, String) = sqlx::query_as(
        "SELECT text, delivered_at, posted_channel, posted_ts, blocks_json, platform FROM chat_outbox WHERE id=?")
        .bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(text, "지원 여부를 선택해 주세요.");
    assert!(delivered.is_some());
    assert_eq!(
        (channel.as_deref(), ts.as_deref(), platform.as_str()),
        (Some("DOWNER"), Some(TS), "slack")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&blocks.unwrap()).unwrap(),
        original
    );
    let parts: Vec<String> =
        sqlx::query_scalar("SELECT report_json FROM report_delivery_parts WHERE outbox_id=?")
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(parts.len(), 1);
    let report: Report = serde_json::from_str(&parts[0]).unwrap();
    assert_eq!(
        (report.source.as_str(), report.topic_key.as_str()),
        ("autopilot", "card:42")
    );
    let status = ferryx_hub_engine::control::report_status_reply(&pool, id).await;
    assert_eq!(
        (status["delivery"].as_str(), status["ts"].as_str()),
        (Some("delivered"), Some(TS))
    );

    // Owner rules recorded after adoption govern the adopted card.
    let scope =
        ferryx_hub_engine::report_rules::scope_from_alert("autopilot", None, None, Some("card:42"));
    ferryx_hub_engine::report_rules::record(
        &pool,
        &scope,
        ferryx_hub_engine::report_rules::Effect::Mute,
        "stop",
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        ferryx_hub_engine::report_gate::check_parent_policy(&pool, id)
            .await
            .unwrap(),
        ferryx_hub_engine::report_gate::ParentPolicy::Muted { .. }
    ));

    // Exactly one verification read; the replay and the conflict did not call Slack; nothing posted.
    let calls = calls.lock().unwrap();
    let methods: Vec<&str> = calls.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(methods, ["auth.test", "conversations.history"]);
    let history = &calls[1].1;
    assert_eq!(
        (
            history["channel"].as_str(),
            history["latest"].as_str(),
            history["oldest"].as_str(),
            history["inclusive"].as_str()
        ),
        (Some("DOWNER"), Some(TS), Some(TS), Some("true"))
    );
}
