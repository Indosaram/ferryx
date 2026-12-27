    use ferryx_hub_engine::supervisor::adapters::*;
    use ferryx_hub_core::agent_control::AgentOp;
    use std::sync::Arc;
    use sqlx::SqlitePool;
    use ferryx_hub_core::agent_control::AgentControl as _;
    use ferryx_hub_core::agent_control::RecordingControl;
    use serde_json::json;

    use ferryx_hub_engine::supervisor::panel_contract::{SessionControl, SessionRef};
    use ferryx_hub_engine::supervisor::session_control::AgentSessionControl;

    fn session(host: &str, id: &str) -> SessionRef {
        SessionRef::new(host, id)
    }

    async fn owned_pool() -> SqlitePool {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        ferryx_hub_engine::supervisor::provision_owner(
            &pool,
            "slack:T1:U-owner",
            "ferryx",
            "github.com/example/ferryx",
            "host-a",
            "/repo/.git",
        )
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn the_session_tools_reach_agent_control_routed_and_marked_as_the_supervisor() {
        let recording = Arc::new(RecordingControl::default());
        let guarded = Arc::new(SupervisorAgentControl::new(
            recording.clone(),
            vec!["mac".to_owned()],
            owned_pool().await,
        ));
        let control = AgentSessionControl::new(guarded);

        control.stop(&session("mac", "s1")).await.unwrap();
        control
            .send(&session("local", "s2"), "continue")
            .await
            .unwrap();
        control
            .answer(&session("far", "s3"), "p1", Some("r7"), 1)
            .await
            .unwrap();
        control.read_tail(&session("mac", "s1"), 1).await.ok();

        let ops = recording.ops();
        assert_eq!(ops[0].0, None, "the gateway's own host id is this computer");
        assert!(matches!(&ops[0].1, AgentOp::Stop { session_id, request_id }
            if session_id == "s1" && is_supervisor_request(Some(request_id.as_str()))));
        assert_eq!(ops[1].0, None);
        assert!(matches!(&ops[1].1, AgentOp::Send { text, request_id, .. }
            if text == "continue" && is_supervisor_request(Some(request_id.as_str()))));
        assert_eq!(
            ops[2].0.as_deref(),
            Some("far"),
            "another host id is a paired host"
        );
        assert!(
            matches!(&ops[2].1, AgentOp::Answer { prompt_id, screen_revision, answer, request_id, .. }
            if prompt_id == "p1" && screen_revision == "r7"
                && answer == &json!({"optionIndex": 1})
                && is_supervisor_request(Some(request_id.as_str())))
        );
        assert!(matches!(&ops[3].1, AgentOp::Read { .. }));
    }

    #[tokio::test]
    async fn without_a_single_supervisor_owner_nothing_is_sent() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let recording = Arc::new(RecordingControl::default());
        let guarded = SupervisorAgentControl::new(recording.clone(), Vec::new(), pool.clone());
        assert!(guarded.execute(None, AgentOp::List).await.is_err());
        assert!(recording.ops().is_empty());

        ferryx_hub_engine::supervisor::provision_owner(
            &pool,
            "slack:T1:U-owner",
            "ferryx",
            "github.com/example/ferryx",
            "host-a",
            "/repo/.git",
        )
        .await
        .unwrap();
        guarded.execute(None, AgentOp::List).await.unwrap();
        assert_eq!(recording.ops().len(), 1);
    }
