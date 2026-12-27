use ferryx_hub_engine::chat::slash::*;
use ferryx_hub_engine::agent_control::RecordingControl;
use serde_json::Value;
use sqlx::SqlitePool;
use ferryx_hub_engine::chat::commands::{
    help_text, parse_command, session_key, HuddleAction, ListAction, SessionsCommand, SlackCommand,
    SlashInvocation,
};
use ferryx_hub_engine::chat::session::SessionKey;
use ferryx_hub_engine::agent_control::{AgentControl, AgentOp};
use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::lanes::kibitzer::ModelTurn;
use ferryx_hub_engine::storage::now_rfc3339;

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
    let yolo = execute(&env, &invocation("/omo-yolo", "on")).await.unwrap();
    assert!(yolo.ephemeral);
    assert!(yolo.text.contains("YOLO is on"));
    let listed = execute(&env, &invocation("/omo-cron", "list"))
        .await
        .unwrap();
    assert!(listed.text.contains("daily"));
    let stopped = execute(&env, &invocation("/omo-stop", "")).await.unwrap();
    assert!(stopped.text.contains("Stopped"));
    assert!(matches!(
        control.ops.lock().unwrap().last(),
        Some((_, AgentOp::Stop { session_id, .. })) if session_id == "meta"
    ));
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
