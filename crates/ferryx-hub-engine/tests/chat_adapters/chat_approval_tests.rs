use ferryx_hub_core::agent_control::AgentOp;
use ferryx_hub_engine::chat::approval::*;
use serde_json::json;

#[test]
fn an_owner_click_becomes_an_answer_and_a_stranger_does_not() {
    let payload = json!({
        "type": "block_actions",
        "user": {"id": "UOWNER"},
        "actions": [{"value": "ferryx:approval:pane-1:prompt-9:rev-42:0:once"}]
    });
    let op = slack_approval_op(&payload, "UOWNER", "local")
        .unwrap()
        .unwrap();
    match op {
        AgentOp::Answer {
            session_id,
            prompt_id,
            screen_revision,
            answer,
            request_id,
        } => {
            assert_eq!(session_id, "pane-1");
            assert_eq!(prompt_id, "prompt-9");
            assert_eq!(screen_revision, "rev-42");
            assert_eq!(answer["optionIndex"], 0);
            assert_eq!(request_id, "slack-approval:local:pane-1:rev-42:prompt-9");
        }
        other => panic!("expected answer, got {other:?}"),
    }
    let stranger = json!({
        "type": "block_actions",
        "channel": {"id": "C0C9XG5FP8W"},
        "user": {"id": "USTRANGER"},
        "actions": [{"value": "ferryx:approval:pane-1:prompt-9:rev-42:0:once"}]
    });
    assert!(slack_approval_op(&stranger, "UOWNER", "local").is_err());
    let owner_in_channel = json!({
        "type": "block_actions",
        "channel": {"id": "C0C9XG5FP8W"},
        "user": {"id": "UOWNER"},
        "actions": [{"value": "ferryx:approval:pane-1:prompt-9:rev-42:0:once"}]
    });
    assert!(
        slack_approval_op(&owner_in_channel, "UOWNER", "").is_err(),
        "an approval is never answered in a shared channel, even by the owner"
    );
    let owner_in_dm = json!({
        "type": "block_actions",
        "container": {"channel_id": "D0OWNERDM"},
        "user": {"id": "UOWNER"},
        "actions": [{"value": "ferryx:approval:pane-1:prompt-9:rev-42:0:once"}]
    });
    assert!(matches!(
        slack_approval_op(&owner_in_dm, "UOWNER", ""),
        Ok(Some(AgentOp::Answer { .. }))
    ));
}

fn request_id_of(session: &str, revision: &str, host: &str, index: u32) -> String {
    let payload = json!({
        "type": "block_actions",
        "user": {"id": "UOWNER"},
        "actions": [{"value": format!("ferryx:approval:{session}:same-prompt:{revision}:{index}:once")}]
    });
    match slack_approval_op(&payload, "UOWNER", host)
        .unwrap()
        .unwrap()
    {
        AgentOp::Answer { request_id, .. } => request_id,
        other => panic!("expected answer, got {other:?}"),
    }
}

#[test]
fn the_same_prompt_text_on_two_sessions_does_not_share_a_request_id() {
    let pane_a = request_id_of("pane-a", "rev-1", "local", 2);
    let pane_b = request_id_of("pane-b", "rev-1", "local", 2);
    let next_revision = request_id_of("pane-a", "rev-2", "local", 2);
    let other_host = request_id_of("pane-a", "rev-1", "host-b", 2);
    let same_option_again = request_id_of("pane-a", "rev-1", "local", 2);
    let other_option = request_id_of("pane-a", "rev-1", "local", 0);
    assert_ne!(pane_a, pane_b);
    assert_ne!(pane_a, next_revision);
    assert_ne!(pane_a, other_host);
    assert_eq!(pane_a, same_option_again);
    // The option is not part of the key: a repeat of the same option replays,
    // and a different option conflicts as already answered.
    assert_eq!(pane_a, other_option);
    assert_eq!(
        click_failure_kind(
            "REQUEST_CONFLICT this request id was already used with a different payload"
        ),
        ClickFailure::AlreadyAnswered
    );
    assert_eq!(
        click_failure_kind(
            "REQUEST_CONFLICT the screen changed since the card was read; nothing was sent"
        ),
        ClickFailure::Stale
    );
    assert_eq!(
            click_failure_kind("REQUEST_CONFLICT this request id is already in flight; its outcome must be resolved before it is reused"),
            ClickFailure::InFlight
        );
}

#[test]
fn a_retired_decision_word_button_never_picks_an_option() {
    let payload = serde_json::json!({
        "type": "block_actions",
        "user": {"id": "UOWNER"},
        "ferryx": {"sessionId": "pane-1", "screenRevision": "rev-1"},
        "actions": [{"value": "omon:approval:prompt-9:always"}]
    });
    let refused = slack_approval_op(&payload, "UOWNER", "local").expect_err("no answer");
    assert_eq!(
        ferryx_hub_engine::chat::approval::click_failure_kind(&refused.to_string()),
        ferryx_hub_engine::chat::approval::ClickFailure::Stale
    );
}
