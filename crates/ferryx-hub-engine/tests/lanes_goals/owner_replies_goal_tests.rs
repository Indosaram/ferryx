use ferryx_hub_engine::agent_control::RecordingControl;
use ferryx_hub_engine::agent_control::{AgentControl, AgentOp};
use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::lanes::owner_replies::*;
use ferryx_hub_engine::lanes::state::reopen_unless_supervised;
use ferryx_hub_engine::lanes::state::{insert_lane, set_pane, transition, LaneStatus};
use ferryx_hub_engine::storage::now_rfc3339;
use sqlx::SqlitePool;

async fn finished_lane(pool: &SqlitePool, key: &str, to: LaneStatus) {
    insert_lane(pool, key, "Ledger", "lead-key", "/tmp", "file marker")
        .await
        .unwrap();
    set_pane(pool, key, "pane-7").await.unwrap();
    transition(pool, key, LaneStatus::Working, Some("launched"))
        .await
        .unwrap();
    if to != LaneStatus::Working {
        transition(pool, key, to, Some("forced: test"))
            .await
            .unwrap();
    }
    sqlx::query("UPDATE lanes SET thread_channel_id = 'slack:C1:111.1' WHERE key = ?")
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
}

fn reply<'a>(author: &'a str, id: &'a str, text: &'a str) -> OwnerReply<'a> {
    OwnerReply {
        channel: "C1",
        thread_ts: "111.1",
        author,
        owner: "UOWNER",
        message_id: id,
        text,
    }
}

/// A closed lane of legacy origin (it existed when the startup conversion marked the history)
/// is never reopened or sent to: the reply is consumed, recorded refused with the typed code,
/// and the owner is told once; a redelivery adds nothing. Once adopted, the lane is the
/// supervisor's and the reply takes normal routing.
#[tokio::test]
async fn an_owner_reply_in_a_closed_legacy_lane_is_a_typed_refusal_that_revives_nothing() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    finished_lane(&pool, "ledger", LaneStatus::Closed).await;
    sqlx::query(
        "INSERT OR IGNORE INTO supervisor_legacy_history(id, source, detected_at) VALUES(1, 'upgrade', ?)",
    )
    .bind(now_rfc3339())
    .execute(&pool)
    .await
    .unwrap();
    ferryx_hub_engine::supervisor::cutover::convert_at_startup(
        &pool,
        std::time::Duration::from_secs(5),
    )
    .await
    .unwrap();
    let control = RecordingControl::default();
    for _ in 0..2 {
        assert!(intercept(
            &pool,
            &control,
            &reply("UOWNER", "m1", "pick this up again")
        )
        .await
        .unwrap());
    }
    assert!(
        control.ops().is_empty(),
        "nothing was sent to the legacy pane"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'ledger'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "closed");
    let (state, error): (String, Option<String>) =
        sqlx::query_as("SELECT state, error FROM lane_owner_replies WHERE message_id = 'm1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "refused");
    assert!(error
        .unwrap()
        .starts_with(ferryx_hub_engine::lanes::runner::LEGACY_LANE_HISTORICAL));
    let told: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM lane_events WHERE lane_key = 'ledger' AND kind = 'owner_reply_failed'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(told.len(), 1, "the owner is told once");
    assert!(told[0].starts_with(ferryx_hub_engine::lanes::runner::LEGACY_LANE_HISTORICAL));

    // A lane created after the conversion is not history: the owner's reply reopens it.
    finished_lane(&pool, "fresh", LaneStatus::Failed).await;
    sqlx::query("UPDATE lanes SET thread_channel_id = 'slack:C1:222.2' WHERE key = 'fresh'")
        .execute(&pool)
        .await
        .unwrap();
    let fresh = OwnerReply {
        thread_ts: "222.2",
        ..reply("UOWNER", "m2", "again")
    };
    assert!(intercept(&pool, &control, &fresh).await.unwrap());
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'fresh'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "working");
}

/// An adoption that commits between intercept's lookup and its claim, on both paths: a lane
/// that is not history (the reopen in `apply` refuses it, so the claim is deleted) and a lane
/// under a legacy goal (the history refusal re-checks ownership after its claim). The race is
/// driven deterministically: the adoption's `adopt:` row is hidden from the lookup and a
/// trigger restores it in the claim's own insert. Each reply, and its redelivery, is left to
/// normal routing; nothing is reopened, sent, refused or announced.
#[tokio::test]
async fn a_reply_racing_an_adoption_is_left_to_normal_routing_on_both_paths() {
    use ferryx_hub_engine::supervisor::admission::{
        adopt_work, ActorContext, AdoptWork, OwnerChoices,
    };
    use ferryx_hub_engine::supervisor::{
        bind_project_host, create_project, ensure_identity, ChannelProvider,
    };
    const OWNER: &str = "slack:T1:UOWNER";
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let identity = ensure_identity(&pool, OWNER).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ledger",
        "github.com/example/ledger",
    )
    .await
    .unwrap();
    bind_project_host(&pool, &project.project_id, "host-a", "/tmp/.git")
        .await
        .unwrap();
    let runtime = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
    for (key, thread) in [("plain", "1.1"), ("goal", "2.2")] {
        insert_lane(
            &pool,
            key,
            "Ledger",
            "lead-key",
            "/tmp",
            "merged acme/app#12",
        )
        .await
        .unwrap();
        set_pane(&pool, key, "pane-7").await.unwrap();
        sqlx::query("UPDATE lanes SET status = 'failed', thread_channel_id = ? WHERE key = ?")
            .bind(format!("slack:C1:{thread}"))
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
    }
    ferryx_hub_engine::goals::contract::set_contract(
        &pool,
        "goal",
        &[ferryx_hub_engine::goals::contract::RequirementSpec {
            id: "r1".into(),
            text: "ship".into(),
            verifier: "cargo test".into(),
        }],
        ferryx_hub_engine::goals::types::GoalMode::Full,
        5,
    )
    .await
    .unwrap();
    assert!(
        !ferryx_hub_engine::lanes::runner::legacy_history(&pool, "plain")
            .await
            .unwrap()
    );
    assert!(
        ferryx_hub_engine::lanes::runner::legacy_history(&pool, "goal")
            .await
            .unwrap()
    );
    for key in ["plain", "goal"] {
        let actor = ActorContext {
            principal: OWNER.into(),
            source_adapter: ChannelProvider::messenger("slack"),
            source_message_id: format!("m-{key}"),
            source_body: "adopt it".into(),
            original_body: None,
            channel_binding_id: None,
            choices: OwnerChoices::default(),
        };
        let adopt = AdoptWork {
            lane_key: key.into(),
            project_id: None,
            host_id: None,
            requirements: Vec::new(),
        };
        adopt_work(&pool, &runtime, &actor, &adopt).await.unwrap();
        sqlx::query("UPDATE supervisor_requests SET source_message_id = 'hidden:' || ? WHERE source_message_id = 'adopt:' || ?")
            .bind(key)
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            !ferryx_hub_engine::supervisor::supervisor_owns_lane(&pool, key)
                .await
                .unwrap()
        );
    }
    sqlx::query(
        "CREATE TRIGGER adoption_after_lookup AFTER INSERT ON lane_owner_replies BEGIN
           UPDATE supervisor_requests SET source_message_id = 'adopt:' || NEW.lane_key
            WHERE source_message_id = 'hidden:' || NEW.lane_key;
         END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let control = RecordingControl::default();
    for (key, thread) in [("plain", "1.1"), ("goal", "2.2")] {
        let race = OwnerReply {
            thread_ts: thread,
            ..reply("UOWNER", key, "keep going")
        };
        for attempt in ["first", "redelivered"] {
            assert!(
                !intercept(&pool, &control, &race).await.unwrap(),
                "{key} {attempt}"
            );
        }
        assert!(
            ferryx_hub_engine::supervisor::supervisor_owns_lane(&pool, key)
                .await
                .unwrap(),
            "{key}"
        );
        let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
            .bind(key)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "failed", "{key}: not reopened");
    }
    assert!(control.ops().is_empty(), "nothing reached a legacy pane");
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_owner_replies")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the claims are forgotten");
    let told: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = 'owner_reply_failed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(told, 0, "no history refusal was announced");
}
