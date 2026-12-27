use chrono::{DateTime, TimeZone as _, Utc};
use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::report_gate::*;
use ferryx_hub_engine::storage::WriteTx;
use regex::Regex;
use sha2::{Digest as _, Sha256};
use sqlx::SqlitePool;
use std::sync::OnceLock;

#[tokio::test]
async fn deferred_cards_keep_buttons_receipts_and_obey_new_mutes() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let scope =
        ferryx_hub_engine::report_rules::scope_from_alert("autopilot", None, None, Some("card:42"));
    ferryx_hub_engine::report_rules::record(
        &pool,
        &scope,
        ferryx_hub_engine::report_rules::Effect::Digest,
        "digest",
        None,
    )
    .await
    .unwrap();
    let input = serde_json::json!({"op":"report", "source":"autopilot", "topic":"card:42",
        "salience":"decision", "body":"승인 여부를 선택해 주세요.", "state":"draft:1",
        "blocks":[{"type":"actions","elements":[{"type":"button","action_id":"approve:42"}]}]});
    let ferryx_hub_engine::control::ControlOp::Report(mut request) =
        ferryx_hub_engine::control::parse_control(&input.to_string()).unwrap()
    else {
        panic!("report expected");
    };
    let admitted = ferryx_hub_engine::control::report_reply(&pool, "owner", &request).await;
    assert_eq!(admitted["decision"], "digest");
    let id = admitted["outbox_id"].as_i64().unwrap();
    assert_eq!(
        ferryx_hub_engine::control::report_status_reply(&pool, id).await["delivery"],
        "pending"
    );
    let duplicate = ferryx_hub_engine::control::report_reply(&pool, "owner", &request).await;
    assert_eq!(duplicate["decision"], "duplicate");
    assert_eq!(duplicate["outbox_id"], admitted["outbox_id"]);
    let (slot, blocks): (String, String) =
        sqlx::query_as("SELECT report_not_before,blocks_json FROM chat_outbox WHERE id=?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let slot = DateTime::parse_from_rfc3339(&slot)
        .unwrap()
        .with_timezone(&Utc);
    assert!(
        prepare_delivery_at(&pool, id, slot - chrono::Duration::seconds(1))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        prepare_delivery_at(&pool, id, slot).await.unwrap(),
        Some(request.body.clone())
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&blocks).unwrap(),
        input["blocks"]
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM report_digest_pending")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    request.state = "draft:2".into();
    let replacement = ferryx_hub_engine::control::report_reply(&pool, "owner", &request).await;
    let replacement_id = replacement["outbox_id"].as_i64().unwrap();
    assert_ne!(replacement_id, id);
    assert_eq!(
        ferryx_hub_engine::control::report_status_reply(&pool, id).await["delivery"],
        "cancelled"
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
    assert!(
        prepare_delivery_at(&pool, replacement_id, slot + chrono::Duration::days(2))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        ferryx_hub_engine::control::report_status_reply(&pool, replacement_id).await["delivery"],
        "cancelled"
    );
}
