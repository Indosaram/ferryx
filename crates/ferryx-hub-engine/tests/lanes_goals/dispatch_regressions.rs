use ferryx_hub_core::storage::WriteTx as _;
use ferryx_hub_engine::chat::session::SessionKey;
use ferryx_hub_engine::lanes::dispatch::*;
use sqlx::SqlitePool;

struct Fixture {
    pool: SqlitePool,
    lead: String,
    now: chrono::DateTime<chrono::Utc>,
}

impl Fixture {
    async fn new() -> Self {
        Self {
            pool: ferryx_hub_core::storage::memory().await.unwrap(),
            lead: SessionKey::new("slack", None::<String>, "DQA", None::<String>, "UOWNER")
                .with_bot_id("UBOT")
                .storage_key(),
            now: chrono::DateTime::parse_from_rfc3339("2026-11-27T01:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        }
    }

    async fn event(&self, subject: &str, state: &str, body: &str) {
        sqlx::query("INSERT INTO lane_events(lead_session_key,kind,body,created_at,subject_id,state_id) VALUES(?,'action_loop',?,?,?,?)")
            .bind(&self.lead).bind(body)
            .bind((self.now - chrono::Duration::minutes(1)).to_rfc3339())
            .bind(subject).bind(state).execute(&self.pool).await.unwrap();
    }

    async fn tick(&self) -> usize {
        dispatch_tick(
            &self.pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            self.now,
            |_, _| async { true },
        )
        .await
        .unwrap()
    }

    async fn replay_fixture(&self) -> usize {
        let fixture: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../../ferryx-hub/tests/fixtures/lane_events_20261127.json"
        ))
        .unwrap();
        let mut pr_turns = 0;
        let mut now =
            chrono::DateTime::parse_from_rfc3339(fixture[0]["created_at"].as_str().unwrap())
                .unwrap()
                .with_timezone(&chrono::Utc)
                + chrono::Duration::seconds(31);
        for item in fixture.iter().take(8) {
            let body = item["body"].as_str().unwrap();
            let at = chrono::DateTime::parse_from_rfc3339(item["created_at"].as_str().unwrap())
                .unwrap()
                .with_timezone(&chrono::Utc);
            sqlx::query("INSERT INTO lane_events(lead_session_key,kind,body,created_at,subject_id,state_id) VALUES(?,?,?,?,?,?)")
                .bind(&self.lead).bind("action_loop").bind(body).bind(at.to_rfc3339())
                .bind("action_loop:github:Indosaram/ferryx#50").bind("fixture-head-a")
                .execute(&self.pool).await.unwrap();
            now = now.max(at + chrono::Duration::seconds(31));
            let admitted = dispatch_tick(
                &self.pool,
                &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
                now,
                |_, _| async { true },
            )
            .await
            .unwrap();
            pr_turns += admitted;
            now += chrono::Duration::minutes(1);
        }
        let urgent = fixture[8]["body"].as_str().unwrap();
        let urgent_at =
            chrono::DateTime::parse_from_rfc3339(fixture[8]["created_at"].as_str().unwrap())
                .unwrap()
                .with_timezone(&chrono::Utc);
        sqlx::query("INSERT INTO lane_events(lead_session_key,kind,body,created_at,subject_id,state_id) VALUES(?,'inbox_urgent',?,?,?,?)")
            .bind(&self.lead).bind(urgent).bind(urgent_at.to_rfc3339()).bind("inbox_urgent:fixture").bind("due-fixture")
            .execute(&self.pool).await.unwrap();
        let urgent_turns = dispatch_tick(
            &self.pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            now.max(urgent_at),
            |_, _| async { true },
        )
        .await
        .unwrap();
        assert_eq!(pr_turns, 1, "PR deliveries collapse to one lead turn");
        assert_eq!(urgent_turns, 1, "urgent inbox still gets a turn");
        pr_turns + urgent_turns
    }
}

#[tokio::test]
async fn the_same_pr_notice_with_new_wording_does_not_wake_the_lead_again() {
    // Given: an admitted revision of a PR.
    let fixture = Fixture::new().await;
    fixture
        .event(
            "action_loop:github:Indosaram/ferryx#50",
            "head-a",
            "first wording",
        )
        .await;
    assert_eq!(fixture.tick().await, 1);
    fixture
        .event(
            "action_loop:github:Indosaram/ferryx#50",
            "head-a",
            "entirely different wording",
        )
        .await;
    // When: the producer reports the same fact after a full day.
    let turns = fixture.tick().await;
    // Then: wording cannot buy another turn.
    assert_eq!(turns, 0);
}

#[tokio::test]
async fn a_new_pr_head_wakes_once() {
    // Given: an admitted old head, followed by a new head with unchanged prose.
    let mut fixture = Fixture::new().await;
    fixture
        .event(
            "action_loop:github:Indosaram/ferryx#50",
            "head-a",
            "PR notice",
        )
        .await;
    assert_eq!(fixture.tick().await, 1);
    fixture.now += chrono::Duration::seconds(31);
    fixture
        .event(
            "action_loop:github:Indosaram/ferryx#50",
            "head-b",
            "PR notice",
        )
        .await;
    // When: the new state is dispatched.
    let turns = fixture.tick().await;
    // Then: the new head wakes even though the notice text did not change.
    assert_eq!(turns, 1);
}

#[tokio::test]
async fn redacted_fixture_replay_collapses_pr_notice_without_dropping_urgent_inbox() {
    // Given: the committed, redacted event replay for the incident window.
    let fixture = Fixture::new().await;
    // When: each fixture delivery is replayed through dispatch.
    let turns = fixture.replay_fixture().await;
    // Then: one PR turn and one urgent inbox turn are admitted.
    assert_eq!(turns, 2);
}

#[tokio::test]
async fn quiet_events_ride_on_the_next_waking_turn() {
    // Given: a quiet bot-handled event that has waited longer than the batch window.
    let fixture = Fixture::new().await;
    fixture
        .event("action_loop:inbox:bot-1", "reply-1", "bot handled")
        .await;
    sqlx::query("UPDATE lane_events SET wake_policy = 'quiet'")
        .execute(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(fixture.tick().await, 0);
    sqlx::query("INSERT INTO lane_events(lead_session_key,kind,body,created_at) VALUES(?,'inbox_urgent','inbox:urgent-1',?)")
        .bind(&fixture.lead).bind(fixture.now.to_rfc3339()).execute(&fixture.pool).await.unwrap();
    let mut heard = String::new();
    // When: an urgent event arrives at the same instant, without aging the window.
    let turns = dispatch_tick(
        &fixture.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fixture.now,
        |_, text| {
            heard = text;
            async { true }
        },
    )
    .await
    .unwrap();
    // Then: one immediate turn contains both the wake and the quiet block.
    assert_eq!(turns, 1);
    assert!(heard.contains("[QUIET_EVENTS]"));
    let reasons: Vec<String> =
        sqlx::query_scalar("SELECT delivery_reason FROM lane_events ORDER BY id")
            .fetch_all(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(reasons, ["lead_turn", "lead_turn"]);
}

/// Seeds one fresh GitHub inbox item and flushes it into one `action_loop` event that wakes
/// the lead at once (no quiet-hours hold), returning that event's id.
async fn flushed_github_item(
    fixture: &Fixture,
    id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> i64 {
    sqlx::query(
        "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, link, received_at, raw_hash, collected_at)
         VALUES(?, 'github', ?, 'Ada', 'PR #1 needs review', 'x', 'https://example.com/pr/1', ?, ?, ?)",
    )
    .bind(id).bind(id).bind(now.to_rfc3339()).bind(id).bind(now.to_rfc3339())
    .execute(&fixture.pool).await.unwrap();
    let event =
        ferryx_hub_engine::autonomy::ActionLoop::new(fixture.pool.clone(), fixture.lead.clone())
            .flush(now)
            .await
            .unwrap()
            .expect("the item is listed");
    sqlx::query("UPDATE lane_events SET release_at = NULL, wake_policy = 'wake' WHERE id = ?")
        .bind(event)
        .execute(&fixture.pool)
        .await
        .unwrap();
    event
}

async fn outcome(fixture: &Fixture, key: &str) -> (String, Option<String>, i64) {
    sqlx::query_as("SELECT status, detail, attempts FROM action_loop_outcomes WHERE item_key = ?")
        .bind(key)
        .fetch_one(&fixture.pool)
        .await
        .unwrap()
}

/// 2026-12-10: in 14 days no action-loop item ever left `enqueued` except by the 72 h expiry,
/// so the same PR notice reached the lead every 30 min. A lead turn now closes the item.
#[tokio::test]
async fn a_lead_turn_closes_the_action_loop_item_and_it_is_not_relisted() {
    // Given: one item flushed into an action_loop event.
    let fixture = Fixture::new().await;
    let now = chrono::Utc::now();
    flushed_github_item(&fixture, "pr-1", now).await;
    // When: the event is admitted to a lead turn.
    let later = now + chrono::Duration::seconds(31);
    assert_eq!(
        dispatch_tick(
            &fixture.pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            later,
            |_, _| async { true }
        )
        .await
        .unwrap(),
        1
    );
    // Then: the item is executed as delivered, and later flushes past REQUEUE_AFTER list nothing.
    assert_eq!(
        outcome(&fixture, "github:pr-1").await,
        (
            "executed".to_owned(),
            Some("delivered: lead_turn".to_owned()),
            1
        )
    );
    let action_loop =
        ferryx_hub_engine::autonomy::ActionLoop::new(fixture.pool.clone(), fixture.lead.clone());
    for minutes in [31, 61, 120] {
        let at = now + chrono::Duration::minutes(minutes);
        assert!(
            action_loop.flush(at).await.unwrap().is_none(),
            "re-listed at +{minutes}m"
        );
    }
    let events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = 'action_loop'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(events, 1);
    assert_eq!(outcome(&fixture, "github:pr-1").await.0, "executed");
}

#[tokio::test]
async fn an_undelivered_action_loop_item_still_requeues() {
    // Given: one item flushed into an action_loop event while the lead is busy.
    let fixture = Fixture::new().await;
    let now = chrono::Utc::now();
    let first = flushed_github_item(&fixture, "pr-2", now).await;
    let later = now + chrono::Duration::seconds(31);
    assert_eq!(
        dispatch_tick(
            &fixture.pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            later,
            |_, _| async { false }
        )
        .await
        .unwrap(),
        0
    );
    assert_eq!(outcome(&fixture, "github:pr-2").await.0, "enqueued");
    // When: REQUEUE_AFTER passes without delivery.
    let action_loop =
        ferryx_hub_engine::autonomy::ActionLoop::new(fixture.pool.clone(), fixture.lead.clone());
    let again = action_loop
        .flush(now + chrono::Duration::minutes(31))
        .await
        .unwrap()
        .expect("an item never delivered is listed again");
    // Then: it is re-listed on a new event with a second attempt, still enqueued.
    assert_ne!(again, first);
    assert_eq!(
        outcome(&fixture, "github:pr-2").await,
        ("enqueued".to_owned(), None, 2)
    );
}

#[tokio::test]
async fn only_a_lead_turn_or_supervisor_wake_closes_an_item_and_a_closed_item_is_never_reopened() {
    // Given: one flushed item.
    let fixture = Fixture::new().await;
    let now = chrono::Utc::now();
    let event = flushed_github_item(&fixture, "pr-3", now).await;
    let stamp = now.to_rfc3339();
    // When: the event is receipted for a reason that is not delivery.
    for reason in ["jev_skip", "duplicate", "misrouted", "cron_remediation"] {
        assert_eq!(
            ferryx_hub_engine::autonomy::close_delivered(&fixture.pool, &[event], reason, &stamp)
                .await
                .unwrap(),
            0
        );
    }
    // Then: the item stays open; a supervisor wake closes it.
    assert_eq!(outcome(&fixture, "github:pr-3").await.0, "enqueued");
    assert!(ferryx_hub_engine::autonomy::DELIVERED_REASONS.contains(&SUPERVISOR_WAKE));
    assert_eq!(
        ferryx_hub_engine::autonomy::close_delivered(
            &fixture.pool,
            &[event],
            SUPERVISOR_WAKE,
            &stamp
        )
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        outcome(&fixture, "github:pr-3").await,
        (
            "executed".to_owned(),
            Some("delivered: supervisor_wake".to_owned()),
            1
        )
    );
    // And: even with its seen marker gone (unseen_inbox lists it again), a flush neither lists
    // nor reopens the executed item.
    sqlx::query("DELETE FROM action_loop_seen")
        .execute(&fixture.pool)
        .await
        .unwrap();
    let action_loop =
        ferryx_hub_engine::autonomy::ActionLoop::new(fixture.pool.clone(), fixture.lead.clone());
    assert!(action_loop
        .flush(now + chrono::Duration::minutes(5))
        .await
        .unwrap()
        .is_none());
    assert_eq!(outcome(&fixture, "github:pr-3").await.0, "executed");
}
