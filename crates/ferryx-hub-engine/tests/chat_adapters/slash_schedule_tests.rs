use ferryx_hub_engine::agent_control::AgentOp;
use ferryx_hub_engine::agent_control::RecordingControl;
use ferryx_hub_engine::chat::commands::{HuddleAction, SlashInvocation};
use ferryx_hub_engine::chat::slash::*;

fn invocation(command: &str, text: &str) -> SlashInvocation {
    SlashInvocation {
        command: command.into(),
        text: text.into(),
        user_id: "UOWNER".into(),
        channel_id: "C1".into(),
        team_id: "T1".into(),
        thread_ts: None,
    }
}

#[tokio::test]
async fn yolo_cron_stop_and_huddle_follow_the_gateway() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, next_run_at) VALUES('daily','0 9 * * *','{}','2026-10-23T00:00:00Z')")
        .execute(&pool)
        .await
        .unwrap();
    let control = RecordingControl::default();
    let env = SlashEnv {
        pool: &pool,
        owner_id: "UOWNER",
        bot_user_id: "B1",
        control: &control,
        meta_session_id: "meta",
        huddle_enabled: false,
        model: None,
    };
    // YOLO approves every later action, so it is switched on only in the owner's DM.
    let in_channel = execute(&env, &invocation("/omo-yolo", "on")).await.unwrap();
    assert!(in_channel.ephemeral);
    let on: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action_loop_state WHERE yolo = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(on, 0, "nothing was switched on in the channel");
    let in_dm = SlashInvocation {
        channel_id: "D1".into(),
        ..invocation("/omo-yolo", "on")
    };
    let yolo = execute(&env, &in_dm).await.unwrap();
    assert!(yolo.ephemeral);
    assert!(yolo.text.contains("YOLO is on"));
    let listed = execute(&env, &invocation("/omo-cron", "list"))
        .await
        .unwrap();
    assert!(listed.text.contains("daily"));
    // /omo-stop ends the running turn of this conversation's supervisor session (slash.rs
    // `stop`); it never stops the meta session. With no session route running here nothing is
    // stopped, and the reply says so instead of claiming a stop.
    let stopped = execute(&env, &invocation("/omo-stop", "")).await.unwrap();
    assert!(stopped.ephemeral);
    assert!(
        !stopped.text.contains("Stopped the running turn"),
        "{}",
        stopped.text
    );
    assert!(!stopped.text.contains("멈췄습니다"), "{}", stopped.text);
    assert!(!control
        .ops
        .lock()
        .unwrap()
        .iter()
        .any(|(_, op)| matches!(op, AgentOp::Stop { .. })));
    let huddle = execute(&env, &invocation("/omo-huddle", "status"))
        .await
        .unwrap();
    assert!(huddle.text.contains("huddles are off"));
    let stranger = SlashInvocation {
        user_id: "USTRANGER".into(),
        ..invocation("/omo-status", "")
    };
    let refused = execute(&env, &stranger).await.unwrap();
    assert!(refused.text.contains("not authorized"));
    let line = huddle_line(&HuddleAction::Join("https://slack.example/huddle".into()));
    assert!(line.contains("\"op\":\"join\""));
}
