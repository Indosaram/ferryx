use super::{
    reference_chat_note_history_watch, reference_files, reference_history, reference_types,
    RemoteGatewayState,
};
use std::sync::Arc;

fn stream_for(
    target: &reference_types::ReferenceTargetRef,
    path: std::path::PathBuf,
) -> reference_history::ReferenceHistoryStream {
    reference_history::ReferenceHistoryStream {
        source: reference_types::ReferenceHistorySource::ClaudeTranscript,
        kind: reference_types::ReferenceNativeHistoryKind::Claude,
        availability: reference_types::ReferenceHistoryAvailability::Native,
        stream_id: "stream".into(),
        location: reference_history::ReferenceHistoryLocation::File(path),
        unavailable_reason: None,
        owner: target.clone(),
    }
}

#[tokio::test]
async fn a_resolved_local_stream_registers_and_a_foreign_target_does_not() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("session.jsonl");
    std::fs::write(&path, b"turn\n").expect("transcript");
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(crate::terminal::TerminalService::default()),
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    state.history_watch.disarm_poller();
    let local = reference_types::ReferenceTargetRef::without_provider_session(
        crate::scoped_contracts::TargetRef {
            host_id: reference_files::reference_host_id(),
            owner_id: state.reference_owner_id.clone(),
            epoch: crate::scoped_contracts::Epoch(0),
            backend_session_id: "sess".into(),
        },
    );
    reference_chat_note_history_watch(&state, &local, &stream_for(&local, path.clone())).await;
    assert_eq!(state.history_watch.registration_count(), 1);

    let foreign = reference_types::ReferenceTargetRef::without_provider_session(
        crate::scoped_contracts::TargetRef {
            host_id: "other-host".into(),
            owner_id: state.reference_owner_id.clone(),
            epoch: crate::scoped_contracts::Epoch(0),
            backend_session_id: "other".into(),
        },
    );
    reference_chat_note_history_watch(&state, &foreign, &stream_for(&foreign, path)).await;
    assert_eq!(
        state.history_watch.registration_count(),
        1,
        "a foreign host is not watched; its owner emits its own frame"
    );
}
