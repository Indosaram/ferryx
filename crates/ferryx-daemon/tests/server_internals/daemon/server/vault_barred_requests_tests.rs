use std::collections::HashSet;

use ferryx_agent_control_proto::AgentControlOp as Op;
use ferryx_daemon::daemon::server::request_dispatch::vault_barred_listing;
use ferryx_daemon::daemon::vault_gate::pane_and_descendants;

use super::*;

fn scope(ids: &[&str]) -> HashSet<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

fn control(request: Op) -> DaemonRequest {
    DaemonRequest::AgentControl {
        request,
        host_id: None,
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    }
}

fn read(session: &str) -> DaemonRequest {
    control(Op::Read {
        session_id: session.to_string(),
    })
}

#[test]
fn a_vault_off_pane_may_not_drive_another_pane_or_change_what_others_may_do() {
    let mine = scope(&["mine"]);
    let close = |session: &str| DaemonRequest::Close {
        session_id: session.to_string(),
        purpose: Default::default(),
        remove_panes: false,
    };

    assert!(DaemonServer::open_to_vault_barred(
        &close("mine"),
        Some(&mine)
    ));
    assert!(DaemonServer::open_to_vault_barred(
        &DaemonRequest::Ping,
        Some(&mine)
    ));
    assert!(!DaemonServer::open_to_vault_barred(
        &close("permitted"),
        Some(&mine)
    ));
    assert!(!DaemonServer::open_to_vault_barred(
        &DaemonRequest::AgentControlEnableOwner,
        Some(&mine)
    ));
}

#[test]
fn a_vault_off_pane_reaches_only_its_own_pane_and_its_children_never_another_persons() {
    // Channel A's pane and its spawned child; channel B's pane is vault-off too, but not A's.
    let channel_a = scope(&["channel-a", "a-child"]);
    for request in [
        read("channel-b"),
        control(Op::Wait {
            session_id: "channel-b".into(),
            until: "idle".into(),
            instance: None,
            after_revision: None,
            after: 0,
            timeout_ms: 1,
        }),
        control(Op::Send {
            session_id: "channel-b".into(),
            text: "hi".into(),
            request_id: None,
            expected_conversation_id: None,
            receipt: false,
        }),
        control(Op::Deliver {
            session_id: "channel-b".into(),
            text: "hi".into(),
            request_id: "r".into(),
            observe_ms: 0,
            expected_conversation_id: None,
        }),
        control(Op::Stop {
            session_id: "channel-b".into(),
            request_id: None,
        }),
        control(Op::WaitMulti {
            session_ids: vec!["a-child".into(), "channel-b".into()],
            mode: ferryx_agent_control_proto::WaitMode::Any,
            until: "idle".into(),
            timeout_ms: 1,
        }),
        DaemonRequest::Close {
            session_id: "channel-b".into(),
            purpose: Default::default(),
            remove_panes: false,
        },
        control(Op::Spawn {
            agent: "maho".into(),
            cwd: "/".into(),
            workspace_id: None,
            parent_session_id: Some("channel-b".into()),
            name: None,
            prompt: None,
            command: None,
            args: Vec::new(),
            profile: None,
            request_id: "s".into(),
        }),
    ] {
        assert!(
            !DaemonServer::open_to_vault_barred(&request, Some(&channel_a)),
            "{request:?}"
        );
    }
    assert!(DaemonServer::open_to_vault_barred(
        &read("a-child"),
        Some(&channel_a)
    ));
    assert!(DaemonServer::open_to_vault_barred(
        &control(Op::WaitMulti {
            session_ids: vec!["channel-a".into(), "a-child".into()],
            mode: ferryx_agent_control_proto::WaitMode::All,
            until: "idle".into(),
            timeout_ms: 1,
        }),
        Some(&channel_a)
    ));
}

#[test]
fn a_vault_off_pane_whose_own_pane_is_not_known_reaches_no_pane() {
    assert!(!DaemonServer::open_to_vault_barred(&read("any"), None));
    assert!(DaemonServer::open_to_vault_barred(
        &DaemonRequest::Ping,
        None
    ));
    assert!(!DaemonServer::open_to_vault_barred(
        &control(Op::TurnResult {
            request_id: "r".into()
        }),
        Some(&scope(&["mine"]))
    ));
    assert!(!DaemonServer::open_to_vault_barred(
        &DaemonRequest::RemoteDesktopAgent {
            host: None,
            controller_id: "mine".into(),
            controller_label: "mine".into(),
            op: ferryx_daemon_protocol::protocol::RdAgentOp::Status,
        },
        Some(&scope(&["mine"]))
    ));
    assert!(!DaemonServer::open_to_vault_barred(
        &DaemonRequest::RemoteDesktopShare {
            host: None,
            op: ferryx_daemon_protocol::protocol::RdShareOp::List,
        },
        Some(&scope(&["mine"]))
    ));
    assert!(!DaemonServer::open_to_vault_barred(
        &DaemonRequest::AgentMemoryBlock {
            cwd: "/".into(),
            session_id: Some("mine".into()),
        },
        Some(&scope(&["mine"]))
    ));
}

#[test]
fn the_reach_of_a_pane_follows_its_children_and_their_children_only() {
    let reach = pane_and_descendants(
        "worker",
        [
            ("grandchild", "child"),
            ("child", "worker"),
            ("other-child", "other"),
        ],
    );
    assert_eq!(reach, scope(&["worker", "child", "grandchild"]));
}

#[test]
fn a_vault_off_pane_lists_only_the_panes_it_may_reach() {
    let mine = scope(&["mine"]);
    let listed = vault_barred_listing(
        DaemonResponse::ListSessionsOk {
            epoch: 1,
            sessions: vec!["mine".into(), "someone-else".into()],
        },
        Some(&mine),
    );
    assert!(
        matches!(listed, DaemonResponse::ListSessionsOk { sessions, .. } if sessions == vec!["mine".to_string()])
    );

    let listed = vault_barred_listing(
        DaemonResponse::AgentControlOk {
            result: serde_json::json!({ "sessions": [
                { "sessionId": "mine", "title": "mine" },
                { "sessionId": "someone-else", "title": "a DM", "cwd": "/private", "lastLine": "secret" },
            ]}),
        },
        Some(&mine),
    );
    let DaemonResponse::AgentControlOk { result } = listed else {
        panic!("still an agent-control answer");
    };
    assert_eq!(result["sessions"].as_array().map(Vec::len), Some(1));
    assert_eq!(result["sessions"][0]["sessionId"], "mine");

    let unknown = vault_barred_listing(
        DaemonResponse::ListSessionsOk {
            epoch: 1,
            sessions: vec!["mine".into()],
        },
        None,
    );
    assert!(
        matches!(unknown, DaemonResponse::ListSessionsOk { sessions, .. } if sessions.is_empty())
    );
}
