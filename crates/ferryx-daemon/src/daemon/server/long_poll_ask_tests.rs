use super::{is_long_poll_ask, wait_for_disconnect, DaemonRequest};
use crate::agent_control::{AgentControlOp, AskHold, AskPayload};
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
