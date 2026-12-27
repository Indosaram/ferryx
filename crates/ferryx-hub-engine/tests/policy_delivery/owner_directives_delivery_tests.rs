use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use ferryx_hub_engine::error::{HubError, Result};
use ferryx_hub_engine::judge::{scrub_text, Judge, Purpose};
use ferryx_hub_engine::owner_directives::*;
use ferryx_hub_engine::storage::WriteTx;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// The real 2026-10-29 agreement and the 2026-10-30 correction from the lead bot's memory.
const AGREEMENTS: &str = "# Agreements\n\
- [global] Maho build-in-public 초안을 올리거나 보내지 마세요. <!-- id: 547cefebd6; by: agent; n: 1; since: 2026-10-29; last: 2026-10-29; status: active -->\n\
- [mail] CI 메일은 요약만 보내 주세요 <!-- id: a-ci; by: agent; n: 1; since: 2026-10-20; last: 2026-10-20; status: active -->\n\
- [old] retired one <!-- id: a-old; by: agent; n: 1; since: 2026-10-01; last: 2026-10-01; status: retired -->\n";
const BOUNDARIES: &str = "# Boundaries\n\
- [YYYY-MM-DD] \"<their exact words>\" <!-- src: <ids> -->\n\
- [2026-10-30] \"쿠론을 다시 켜지 말라는게 아니고 컨텐츠 성격이 잘못됐다고 빌드인퍼블릭이면 포모 올만한 주제로 올려야지 이런건 아무도 관심 없음\" (Maho build-in-public: 버그 수정·내부 개선 이야기 금지, 남들이 부러워할 새 기능만. 크론은 켜 둠) <!-- src: 2026-10-30T00:48 slack -->\n";
const HUMAN: &str = "# Human\n\
INSTRUCTION: 새벽에는 알림을 보내지 마세요 (2026-10-25 slack)\n\
INSTRUCTION: Never handle credit card details directly.\n";

#[tokio::test]
async fn judge_delivery_sees_directives_after_long_report() {
    let directive = "2026-10-30 boundary: UNIQUE_DIRECTIVE_NEVER_PAGE_AT_NIGHT";
    let projection = Projection {
        hash: "h".to_owned(),
        body: format!("{FENCE_OPEN}\n- {directive}\n{FENCE_CLOSE}\n"),
        superseded: Vec::new(),
    };
    let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let recorder = seen.clone();
    let judge = Judge::scripted(move |_, state, _| {
        *recorder.lock().unwrap() = state.to_owned();
        "none".to_owned()
    });
    let judgment = judge_delivery(&judge, &projection, &"r".repeat(10_000)).await;
    assert_eq!(judgment.verdict, DeliveryVerdict::None);
    assert!(seen
        .lock()
        .unwrap()
        .contains("UNIQUE_DIRECTIVE_NEVER_PAGE_AT_NIGHT"));
}

#[tokio::test]
async fn cron_prompt_contains_projection() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let (active, superseded) = supersede(parse_all(AGREEMENTS, BOUNDARIES, HUMAN), &same_scope);
    let stored = store(&pool, project(&active), superseded).await.unwrap();
    let latest = latest(&pool).await.unwrap().unwrap();
    assert_eq!(latest.hash, stored.hash);
    assert_eq!(latest.superseded.len(), 1);
    let prompt =
        ferryx_hub_engine::cron_exec::compose_task(Some(&latest), "", "daily digest", None);
    assert!(prompt.starts_with(HEADER));
    assert!(prompt.contains("포모 올만한 주제로 올려야지"));
    assert!(!prompt.contains("올리거나 보내지 마세요"));
    assert!(prompt.contains(ferryx_hub_engine::cron_exec::CRON_HINT));
    assert!(prompt.find(HEADER) < prompt.find("daily digest"));
}

fn directive(text: &str, date: NaiveDate) -> Directive {
    Directive {
        kind: DirectiveKind::Agreement,
        date,
        text: text.into(),
        id: format!("agreement:{}", short_hash(text)),
    }
}

/// A fresh directory for one test's login config, never the owner's real one.
fn scratch_login_config(name: &str) -> PathBuf {
    std::env::temp_dir()
        .join(format!(
            "owner-directive-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ))
        .join("outsourcing-autopilot/login.json")
}

/// Verification 2 of todo 23: on the owner-message path a one-off request, and a
/// default-project "name" that is no known project (`기본 프로젝트 알려줘`), change nothing
/// and go to the engine (`None`).
#[tokio::test]
async fn one_off_requests_reach_the_engine_and_change_nothing() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let identity = ferryx_hub_engine::supervisor::ensure_identity(&pool, "slack:T1:U-owner")
        .await
        .unwrap();
    ferryx_hub_engine::supervisor::create_project(
        &pool,
        &identity.supervisor_id,
        "Ferryx",
        "github.com/example/ferryx",
    )
    .await
    .unwrap();
    let path = scratch_login_config("one-off");
    for text in [
        "메일 알림 요약해줘",
        "메일 보고 요약해줘",
        "카톡 알림 요약해서 보여줘",
        "깃허브 알림 요약",
        "github 알림 요약 보내줘",
        "모든 알림 요약해줘",
        "메일 알림 다시 보내줘",
        "메일 알림 보내줘",
        "카톡 알림 바로 보내줘",
        "크몽 카카오로 로그인해줘",
        "크몽 카카오 로그인 해줘",
        "크몽에 카카오로 로그인 좀 해줘",
        "크몽 카카오로 로그인해서 메시지 확인해줘",
        "기본 프로젝트 알려줘",
        "기본 프로젝트 뭐야",
        "기본 프로젝트 보여줘",
        "기본 프로젝트 정리해줘",
        "기본 프로젝트 만들어줘",
    ] {
        let reply = with_test_login_config(path.clone(), apply_owner_message(&pool, text)).await;
        eprintln!("{text}: reply {reply:?}");
        assert_eq!(reply, None, "{text}");
    }
    assert!(ferryx_hub_engine::report_rules::active_rules(&pool)
        .await
        .unwrap()
        .is_empty());
    let default: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(DEFAULT_PROJECT_KEY)
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert_eq!(default, None);
    assert!(!path.exists());
    // A known project name is still a setting.
    let reply = apply_owner_message(&pool, "기본 프로젝트는 ferryx로 해")
        .await
        .unwrap();
    assert!(reply.contains("Ferryx"), "{reply}");
}

#[tokio::test]
async fn a_default_project_directive_names_one_known_project() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let identity = ferryx_hub_engine::supervisor::ensure_identity(&pool, "slack:T1:U-owner")
        .await
        .unwrap();
    let project = ferryx_hub_engine::supervisor::create_project(
        &pool,
        &identity.supervisor_id,
        "Ferryx",
        "github.com/example/ferryx",
    )
    .await
    .unwrap();
    let outcome = apply_directive_with(&pool, "기본 프로젝트는 ferryx로 해", None, None)
        .await
        .unwrap();
    eprintln!("reply: {}", outcome.reply);
    let stored: String = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(DEFAULT_PROJECT_KEY)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, project.project_id);
    assert!(
        apply_directive_with(&pool, "기본 프로젝트는 kotoba로 해", None, None)
            .await
            .is_err()
    );
}
