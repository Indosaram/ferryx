use chrono::{DateTime, Utc};
use ferryx_hub_engine::error::{HubError, Result};
use ferryx_hub_engine::inbox_sources::*;
use ferryx_hub_engine::storage::now_rfc3339;
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::{BTreeMap, HashMap, HashSet};

fn source_item(source: &'static str, source_ref: &str, snippet: &str) -> SourceItem {
    SourceItem {
        source,
        source_ref: source_ref.into(),
        snippet: snippet.into(),
        received_at: DateTime::parse_from_rfc3339("2026-10-23T05:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        thread_ref: Some("room".into()),
        author: Some("friend".into()),
        title: Some("t".into()),
        link: None,
        room_type: None,
        mail_categories: Vec::new(),
    }
}

#[tokio::test]
async fn an_owner_kakao_reply_closes_only_that_rooms_earlier_owner_items() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let rules = ferryx_hub_engine::inbox_prefilter::PrefilterRules {
        owner_kakao_authors: vec!["윤인도".to_owned()],
        ..Default::default()
    };
    let at = |minute: i64| {
        DateTime::parse_from_rfc3339("2026-10-23T05:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + chrono::Duration::minutes(minute)
    };
    let mut asked = source_item("kakao", "1", "긴급");
    asked.room_type = Some("DirectChat".into());
    let mut other = source_item("kakao", "2", "청약서 보낼까");
    other.room_type = Some("DirectChat".into());
    other.thread_ref = Some("other-room".into());
    let mut later = source_item("kakao", "3", "또 하나");
    later.room_type = Some("DirectChat".into());
    later.received_at = at(20);
    assert_eq!(
        commit_with_rules(&pool, &[asked, other, later], &rules)
            .await
            .unwrap(),
        3
    );
    for id in ["kakao:1", "kakao:2", "kakao:3"] {
        ferryx_hub_engine::inbox::decide(
            &pool,
            id,
            ferryx_hub_engine::inbox::Class::Owner,
            "owner_must_act",
            None,
        )
        .await
        .unwrap();
    }
    let mut reply = source_item("kakao", "4", "지금 갈게");
    reply.room_type = Some("DirectChat".into());
    reply.author = Some("윤인도".into());
    reply.received_at = at(10);
    assert_eq!(commit_with_rules(&pool, &[reply], &rules).await.unwrap(), 0);
    let statuses: Vec<(String, String)> =
        sqlx::query_as("SELECT item_id, status FROM inbox_decisions ORDER BY item_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        statuses,
        vec![
            ("kakao:1".to_owned(), "done".to_owned()),
            ("kakao:2".to_owned(), "open".to_owned()),
            ("kakao:3".to_owned(), "open".to_owned()),
        ]
    );
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbox_items WHERE id = 'kakao:4'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 0, "the owner's own message is not stored");
}
