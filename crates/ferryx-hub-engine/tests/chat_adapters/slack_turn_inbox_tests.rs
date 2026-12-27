use ferryx_hub_engine::chat::intake::{intake, Incoming, Intake};
use ferryx_hub_engine::chat::session::{SessionKey, SessionState};
use ferryx_hub_engine::chat::slack_turn::*;
use ferryx_hub_engine::chat::turn_outcome::{self, TurnRequest};
use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::running_bot::BotSlot;
use ferryx_hub_engine::supervisor::core_agent::{self, AgentCore};
use ferryx_hub_engine::supervisor::fake_core_host::{core_on, DataDir, FakeCoreHost};
use ferryx_hub_engine::supervisor::obligations::OwnerLanguage;
use ferryx_hub_engine::supervisor::restricted::{self, RestrictedTurn};
use ferryx_hub_proto::harness::Unattendee;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::{Arc, Mutex, OnceLock};

#[tokio::test]
async fn commitment_scope_and_event_identity_survive_the_ledger() {
    use ferryx_hub_engine::report_gate::Decision;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let judge = ferryx_hub_engine::judge::Judge::scripted(|_, _, _| "promise".into());
    // A question the owner asked in a shared channel thread is owed an answer there too.
    let asked = SessionTurn {
        key: SessionKey::new("slack", Some("T1"), "C1", Some("9.0"), ""),
        reply_channel: Some("C1".into()),
        reply_thread: Some("9.0".into()),
        status_ts: Some("9.1".into()),
        text: "근본 원인이 뭐지".into(),
    };
    let tracked = track_reply_commitments(
        &pool,
        &judge,
        "UOWNER",
        &asked,
        "로그를 모으는 중이에요. 결과가 나오면 원인을 정리할게요.",
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    assert!(tracked.opens);
    // An unprompted turn in a channel that is not the owner's lead is still not tracked.
    let unprompted = SessionTurn {
        status_ts: None,
        ..asked.clone()
    };
    assert!(
        !track_reply_commitments(
            &pool,
            &judge,
            "UOWNER",
            &unprompted,
            "결과가 나오면 알려드릴게요.",
            chrono::Utc::now()
        )
        .await
        .unwrap()
        .opens
    );

    // A lane event that also fulfils a promise keeps its inbox identity, so a second
    // report about the same item is still a duplicate.
    ferryx_hub_engine::inbox::ingest(
        &pool,
        "mail:1",
        "mail",
        "mail:1",
        "",
        "2026-10-30T00:00:00Z",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE inbox_items SET author='GitLab' WHERE id='mail:1'")
        .execute(&pool)
        .await
        .unwrap();
    let event = SessionTurn {
        key: SessionKey::new("slack", None::<String>, "D1", None::<String>, "U1"),
        reply_channel: Some("D1".into()),
        reply_thread: None,
        status_ts: None,
        text: "[LANE_EVENT]\n- inbox_urgent: inbox:mail:1 due 2026-10-30".into(),
    };
    let first = delivery_report(
        &pool,
        &event,
        "GitLab 새 위치 로그인 알림을 확인해 주세요.",
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        ferryx_hub_engine::report_gate::queue(&pool, "owner", &first, false)
            .await
            .unwrap()
            .0,
        Decision::Sent
    );
    let mut second = delivery_report(
        &pool,
        &event,
        "그 로그인은 대표님 맥에서 한 것이라 하실 일은 없습니다.",
        true,
    )
    .await
    .unwrap();
    apply_commitments(
        &mut second,
        Commitments {
            fulfils: true,
            opens: false,
        },
    );
    assert_eq!(second.topic_key, "inbox:mail:1");
    assert_eq!(
        ferryx_hub_engine::report_gate::queue(&pool, "owner", &second, false)
            .await
            .unwrap()
            .0,
        Decision::Duplicate
    );
}

#[tokio::test]
async fn urgent_lane_keeps_source_mute_without_a_prior_topic() {
    use ferryx_hub_engine::report_gate::{queue, Decision};
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    ferryx_hub_engine::inbox::ingest(
        &pool,
        "mail:1",
        "mail",
        "1",
        "결제가 필요합니다.",
        "2026-10-30T00:00:00Z",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE inbox_items SET author='billing@example.test' WHERE id='mail:1'")
        .execute(&pool)
        .await
        .unwrap();
    let turn = SessionTurn {
        key: SessionKey::new("slack", None::<String>, "D1", None::<String>, "U1"),
        reply_channel: Some("D1".into()),
        reply_thread: None,
        status_ts: None,
        text: "[LANE_EVENT]\n- inbox_urgent: inbox:mail:1 due 2026-10-30".into(),
    };
    let scope = ferryx_hub_engine::report_rules::scope_from_alert(
        "mail",
        Some("billing@example.test"),
        None,
        None,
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
    let report = delivery_report(&pool, &turn, "결제를 확인해 주세요.", true)
        .await
        .unwrap();
    assert_eq!(report.source, "mail");
    assert_eq!(report.sender.as_deref(), Some("billing@example.test"));
    assert_eq!(
        queue(&pool, "owner", &report, false).await.unwrap().0,
        Decision::Muted
    );
}
