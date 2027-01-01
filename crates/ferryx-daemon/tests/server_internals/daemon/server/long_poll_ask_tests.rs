use super::{holds_retirement_guard, is_long_poll_ask, wait_for_disconnect, DaemonRequest};
use crate::agent_control::{AgentControlOp, AskHold, AskPayload};
use crate::paired_host::client::{Operation, OperationRequest};
use crate::scoped_contracts::Epoch;
use std::time::Duration;

fn ask(blocking: bool) -> DaemonRequest {
    DaemonRequest::AgentControl {
        request: AgentControlOp::Ask(AskPayload {
            request_id: "req-1".into(),
            session_id: "session-1".into(),
            question: "Ship it?".into(),
            options: Vec::new(),
            expires_at_ms: None,
            hold: AskHold {
                blocking,
                ..AskHold::default()
            },
            deliver_to_session: false,
            expected_conversation_id: None,
        }),
        host_id: None,
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    }
}

#[tokio::test]
async fn only_a_blocking_ask_is_a_long_poll_and_its_wait_ends_when_the_caller_hangs_up() {
    assert!(is_long_poll_ask(&ask(true)));
    assert!(
        !is_long_poll_ask(&ask(false)),
        "a --no-wait ask answers at once"
    );

    let (client, server) = tokio::io::duplex(64);
    let (read_half, _write_half) = tokio::io::split(server);
    let mut reader = tokio::io::BufReader::new(read_half);
    drop(client);
    tokio::time::timeout(Duration::from_secs(5), wait_for_disconnect(&mut reader))
        .await
        .expect("a closed peer ends the disconnect wait");
}

/// The daemon of a desktop that follows a paired machine's documents waits for that machine, up
/// to 25 s: its own handover must not wait for that.
#[test]
fn a_forwarded_document_poll_holds_no_guard() {
    let forwarded = |operation| DaemonRequest::PairedHostOperation {
        request: OperationRequest {
            host_id: "host".into(),
            generation: Epoch(1),
            operation,
        },
    };
    let layout = |after_revision| {
        forwarded(Operation::LayoutGet {
            workspace_id: "ws".into(),
            worktree_key: None,
            worktree_folder: None,
            after_revision,
        })
    };
    let view = |after_revision| {
        forwarded(Operation::ViewGet {
            workspace_id: "ws".into(),
            after_revision,
        })
    };
    for (name, request, holds) in [
        ("layout poll", layout(Some(3)), false),
        ("view poll", view(Some(3)), false),
        ("layout read", layout(None), true),
        ("view read", view(None), true),
    ] {
        assert_eq!(holds_retirement_guard(&request), holds, "{name}");
    }
}
