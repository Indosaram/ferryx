//! `GET`/`PUT /api/v1/workspace/view` on the real router over a private loopback listener.
use crate::{
    daemon::server::DaemonServer,
    remote::{
        auth::{DeviceAccessScope, DevicePermission},
        server::create_remote_router,
    },
};
use ferryx_agent_control::events::ObservationDraft;
use ferryx_agent_control::{AgentControlState, AgentStateSource, AgentTier};
use std::{sync::Arc, time::Duration};

const BOUND: Duration = Duration::from_secs(10);

#[tokio::test]
async fn workspace_view_route_read_by_one_client_reaches_the_others_long_poll() {
    let root = tempfile::tempdir().unwrap();
    let server = DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    server
        .session_service()
        .workspace_views
        .set_lane_order_holder(Arc::new(|_| Box::pin(async { false })));
    let state = server.remote_state().clone();
    let pin = state
        .auth_manager
        .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
        .unwrap();
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "view host")
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/api/v1/workspace/view",
        listener.local_addr().unwrap()
    );
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let router = create_remote_router(state.clone());
    let serving = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();

    server
        .session_service()
        .put_layout_for(
            "ws",
            None,
            0,
            vec![crate::remote::machine_protocol::SharedTab {
                content: None,
                id: "t1".into(),
                kind: "terminal".into(),
                label: "t1".into(),
                pinned: false,
                pane_tree: Some(crate::remote::machine_protocol::SharedPane::leaf(
                    "leaf-1", "s1",
                )),
            }],
        )
        .await
        .expect("layout saved");
    for agent_state in [AgentControlState::Working, AgentControlState::Idle] {
        state.agent_events.publish(ObservationDraft {
            session_id: "s1".into(),
            state: agent_state,
            state_source: AgentStateSource::Provider,
            tier: AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: Some("ws".into()),
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        });
    }

    // Client A sees the mark, long-polling from the empty document.
    let marked: serde_json::Value = tokio::time::timeout(BOUND, async {
        client
            .get(format!("{url}?workspaceId=ws&afterRevision=0"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    })
    .await
    .expect("the mark is served");
    let revision = marked["view"]["revision"].as_u64().unwrap();
    let episode = marked["view"]["marks"][0]["episodeId"].clone();
    assert_eq!(marked["view"]["marks"][0]["state"], "unread");

    // Client B parks on that revision; client A then reads the mark.
    let poll = client
        .get(format!("{url}?workspaceId=ws&afterRevision={revision}"))
        .bearer_auth(&token)
        .send();
    let read_body = serde_json::json!({
        "workspaceId": "ws",
        "baseRevision": revision,
        "read": [{"leafId": "leaf-1", "episodeId": episode}],
    });
    let read = client.put(&url).bearer_auth(&token).json(&read_body).send();
    let (polled, written) = tokio::time::timeout(BOUND, async { tokio::join!(poll, read) })
        .await
        .expect("the long-poll wakes on the read");
    assert_eq!(written.unwrap().status().as_u16(), 200);
    let polled: serde_json::Value = polled.unwrap().json().await.unwrap();
    assert!(polled["view"]["marks"][0]["readAt"].is_u64());

    // The same body is now stale: the current document comes back.
    let conflict = client
        .put(&url)
        .bearer_auth(&token)
        .json(&read_body)
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status().as_u16(), 409);
    let conflict: serde_json::Value = conflict.json().await.unwrap();
    assert_eq!(conflict["conflict"], true);
    assert_eq!(conflict["view"], polled["view"]);

    let invalid = client
        .put(&url)
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "workspaceId": "ws",
            "baseRevision": revision + 1,
            "worktreeOrder": ["/etc"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status().as_u16(), 400);
    let unauthorized = client
        .get(format!("{url}?workspaceId=ws"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status().as_u16(), 401);

    let _ = stop.send(());
    serving.await.unwrap();
}
