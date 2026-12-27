//! Program status ingestion wired to the daemon's agent state hub, paired proxy hubs and wire
//! requests, all of which live in the backend.

use std::sync::Arc;

use ferryx_daemon_client::daemon::agent_state::AgentStateHub;
use ferryx_daemon_client::daemon::protocol::{AgentOutcome, AgentStateOrigin, DaemonRequest};
use ferryx_terminal::output_hub::TerminalOutputHub;
use ferryx_terminal::program_status_ingest::ProgramStatusPublisher;
use ferryx_terminal::screen_mirror::ScreenMirror;

const QUERY: &[u8] = b"\x1b]7501;?\x1b\\";
const QUERY_REPLY: &[u8] = b"\x1b]7501;?:states=idle,working,done,blocked,error\
:kinds=permission,question,auth\x1b\\";
/// `msg` is base64 for "Running tests".
const WORKING_REPORT: &[u8] = b"\x1b]7501;state=working:app=claude:msg=UnVubmluZyB0ZXN0cw==\x1b\\";
const DONE_REPORT: &[u8] = b"\x1b]7501;state=done:app=claude\x1b\\";
const PROMPT_START: &[u8] = b"\x1b]133;A\x07";

/// A local session's hub wired to a real agent state hub, as the daemon wires it at startup.
fn answering_hub() -> (TerminalOutputHub, Arc<AgentStateHub>) {
    let hub = TerminalOutputHub::new(64 * 1024);
    let states = Arc::new(AgentStateHub::default());
    let publisher: Arc<dyn ProgramStatusPublisher> = states.clone();
    hub.set_program_status_publisher(publisher);
    hub.register_session("s");
    assert!(hub.enable_program_status("s"));
    (hub, states)
}

fn replies(hub: &TerminalOutputHub, bytes: &[u8]) -> Vec<Vec<u8>> {
    hub.publish_with_replies("s", bytes.to_vec(), None)
        .expect("session")
        .1
}

#[test]
fn program_status_query_gets_exactly_one_reply() {
    let (hub, _states) = answering_hub();
    // A device attributes query in the same chunk stays suppressed: only OSC 7501 passes.
    let mut chunk = b"\x1b[c".to_vec();
    chunk.extend_from_slice(QUERY);
    assert_eq!(replies(&hub, &chunk), vec![QUERY_REPLY.to_vec()]);
    assert!(
        replies(&hub, b"plain output\r\n").is_empty(),
        "a reply is handed out once"
    );

    let mut two = QUERY.to_vec();
    two.extend_from_slice(QUERY);
    assert_eq!(
        replies(&hub, &two).len(),
        2,
        "each query gets its own reply"
    );
}

#[test]
fn program_status_working_report_reaches_summary() {
    let (hub, states) = answering_hub();
    assert!(replies(&hub, WORKING_REPORT).is_empty());
    let state = states.current("s").expect("published");
    assert_eq!(state.state, "working");
    assert_eq!(state.origin, AgentStateOrigin::Protocol);
    assert_eq!(state.agent.as_deref(), Some("claude"));
}

#[test]
fn program_status_prompt_start_drops_working() {
    let (hub, states) = answering_hub();
    replies(&hub, WORKING_REPORT);
    replies(&hub, PROMPT_START);
    let state = states.current("s").expect("published");
    assert_eq!(state.state, "idle");
    // No record is left: the program claims nothing, so screen inference is re-armed.
    assert_eq!(state.origin, AgentStateOrigin::ProcessObserved);
    assert!(!state.origin.claims_activity());
}

/// A paired proxy hub (and any session that did not opt in) never answers the query.
#[test]
fn program_status_paired_hub_never_replies() {
    let hub = std::sync::Arc::new(TerminalOutputHub::new(64 * 1024));
    let proxy = crate::paired_daemon::Proxy::new(
        crate::paired_daemon::Descriptor {
            host_id: "host-key".into(),
            generation: ferryx_foundation::scoped_contracts::Epoch(1),
            target: ferryx_daemon_client::remote::machine_protocol::RemoteTerminalTarget {
                machine_id: "m".into(),
                daemon_epoch: ferryx_foundation::scoped_contracts::Epoch(1),
                session_id: "s".into(),
            },
            after_sequence: None,
        },
        hub.clone(),
    )
    .unwrap();
    let id = proxy.id().to_string();
    let (_chunk, replies) = hub.publish_with_replies(&id, QUERY.to_vec(), None).unwrap();
    assert!(replies.is_empty());
    assert_eq!(hub.acknowledge_program_outcome(&id), None);
}

#[test]
fn program_status_acknowledge_clears_done() {
    let (hub, states) = answering_hub();
    replies(&hub, DONE_REPORT);
    let done = states.current("s").expect("published");
    assert_eq!(
        (done.state.as_str(), done.outcome),
        ("idle", Some(AgentOutcome::Done))
    );

    // What the daemon's acknowledgeAgentOutcome handler does; the hub publishes itself.
    assert_eq!(
        hub.acknowledge_program_outcome("s").expect("opted in"),
        None
    );
    assert_eq!(states.current("s").expect("published").outcome, None);
}

#[test]
fn program_status_release_prunes_working() {
    let (hub, states) = answering_hub();
    replies(&hub, WORKING_REPORT);
    // What the foreground release edge does; the hub publishes itself.
    assert_eq!(hub.program_exited("s", u64::MAX).expect("opted in"), None);
    let state = states.current("s").expect("published");
    assert_eq!(state.state, "idle");
    assert!(!state.origin.claims_activity());
}

/// Finding 3: two summary changes are numbered under the mirror's lock but published after
/// it is released, so they can reach the publisher reversed. The older one must not win:
/// the mirror deduplicates against its newest summary and would never re-report it.
#[test]
fn program_status_changes_published_out_of_order_keep_the_newest() {
    let mut mirror = ScreenMirror::new(80, 24).unwrap();
    assert!(mirror.enable_program_status());
    mirror.feed(WORKING_REPORT);
    let working = mirror
        .take_program_status()
        .summary
        .expect("working change");
    mirror.feed(PROMPT_START);
    let cleared = mirror
        .take_program_status()
        .summary
        .expect("cleared change");
    assert!(cleared.revision > working.revision);
    assert_eq!(cleared.summary, None);

    let states = AgentStateHub::default();
    // The pump that took `working` is preempted; the one that took `cleared` publishes first.
    states.publish("s", &cleared);
    assert!(
        states.current("s").is_none(),
        "nothing the protocol installed to release"
    );
    // The stale working change arriving last is dropped instead of pinning `working`.
    states.publish("s", &working);
    assert!(states.current("s").is_none());

    // In order, the same two changes report working, then release it.
    let ordered = AgentStateHub::default();
    ordered.publish("s", &working);
    assert_eq!(ordered.current("s").expect("working").state, "working");
    ordered.publish("s", &cleared);
    let released = ordered.current("s").expect("released");
    assert_eq!(released.state, "idle");
    assert!(!released.origin.claims_activity());
}

#[test]
fn program_status_acknowledge_request_wire_shape() {
    let request: DaemonRequest =
        serde_json::from_str(r#"{"type":"acknowledgeAgentOutcome","sessionId":"s"}"#).unwrap();
    assert!(
        matches!(request, DaemonRequest::AcknowledgeAgentOutcome { ref session_id, .. } if session_id == "s")
    );
}
