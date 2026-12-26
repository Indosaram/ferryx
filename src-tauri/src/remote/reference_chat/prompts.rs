//! Re-export of [`ferryx_reference_chat::reference_chat::prompts`] plus the `RemoteGatewayState`
//! adapter for [`reference_prompt_occurrence_after_restart`] and its durable `DaemonServer`
//! restart integration tests.

use std::sync::{Arc, Mutex};

use crate::remote::state::RemoteGatewayState;
use crate::scoped_contracts::ScopeError;

use super::types::ReferencePrompt;

pub use ferryx_reference_chat::reference_chat::prompts::*;

/// [reference_prompt_occurrence], with the occurrence a previous run of the daemon journaled.
pub async fn reference_prompt_occurrence_after_restart(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    prompt: Option<ReferencePrompt>,
    screen_revision: &str,
) -> Result<Option<ReferencePrompt>, ScopeError> {
    reference_prompt_occurrence_after_restart_in(
        reference_occurrence_ledger(),
        state,
        session_id,
        prompt,
        screen_revision,
    )
    .await
}

async fn reference_prompt_occurrence_after_restart_in(
    ledger: &Mutex<ReferenceOccurrenceLedger>,
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    prompt: Option<ReferencePrompt>,
    screen_revision: &str,
) -> Result<Option<ReferencePrompt>, ScopeError> {
    let read_open = state.machine_services.as_ref().map(|services| {
        let services = Arc::clone(services);
        move || services.workspaces.journal.open_pending_inputs()
    });
    reference_prompt_occurrence_after_restart_with_reader_in(
        ledger,
        read_open,
        session_id,
        prompt,
        screen_revision,
    )
    .await
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    use crate::scoped_contracts::ScopeErrorCode;

    const CLAUDE_QUESTION: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/question.screen"
    );

    // -----------------------------------------------------------------------------------------
    // Restart: the durable occurrence, and a process that has never seen it
    // -----------------------------------------------------------------------------------------

    use crate::agent_control::pending_input::{
        open as open_pending_input, NewPendingInput, PendingInputOption,
    };
    use crate::daemon::server::DaemonServer;
    use crate::terminal::TerminalService;
    use crate::worktree::registry::WorkspaceRegistry;

    const RESTART_SESSION: &str = "sess-restart-reask";
    const RESTART_PROCESS_SESSION: &str = "sess-restart-process-cache";
    const RESTART_REVISION: &str = "rev-restart-1";
    const RESTART_NOW: u64 = 1_700_000_000;

    /// A private disk journal written by one daemon and reopened by a second one, so the rows come
    /// back from the file and not from the store that wrote them.
    async fn restart_services(
        root: &std::path::Path,
        sessions: Vec<NewPendingInput>,
    ) -> Arc<crate::daemon::MachineServices> {
        let root = root.to_path_buf();
        ferryx_foundation::blocking::run_blocking(move || {
            let config = root.join("config");
            let auth = root.join("auth");
            let first = DaemonServer::new_with_paths(Some(config.clone()), Some(auth.clone()));
            let written = first
                .remote_state()
                .machine_services
                .clone()
                .expect("the daemon owns a machine journal");
            for request in sessions {
                open_pending_input(&written.workspaces.journal, request, RESTART_NOW)
                    .expect("the later occurrence is journaled");
            }
            drop(written);
            drop(first);
            let restarted = DaemonServer::new_with_paths(Some(config), Some(auth));
            Ok::<_, ferryx_foundation::ipc_error::IpcError>(
                restarted
                    .remote_state()
                    .machine_services
                    .clone()
                    .expect("the restarted daemon reopens the same journal"),
            )
        })
        .await
        .expect("daemon journal")
    }

    fn restart_gateway(
        services: Option<Arc<crate::daemon::MachineServices>>,
    ) -> Arc<RemoteGatewayState> {
        let mut gateway = RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        );
        if let Some(services) = services {
            gateway.machine_services = Some(services);
        }
        Arc::new(gateway)
    }

    fn later_occurrence(session: &str, revision: &str, prompt_id: String) -> NewPendingInput {
        NewPendingInput {
            prompt_id,
            session_id: session.to_string(),
            screen_revision: revision.to_string(),
            question: "Which package manager should I use?".into(),
            options: vec![PendingInputOption {
                key: "0".into(),
                label: "npm".into(),
            }],
            kind: "choice".into(),
            needs_confirmation: false,
        }
    }

    fn fresh_ledger() -> Mutex<ReferenceOccurrenceLedger> {
        Mutex::new(ReferenceOccurrenceLedger::default())
    }

    fn open_ids_read_back_from_disk(path: &std::path::Path) -> Vec<String> {
        let mut ids: Vec<String> =
            crate::remote::machine_operation_journal::MachineOperationJournal::open(
                path.to_path_buf(),
            )
            .open_pending_inputs()
            .expect("the journal reads")
            .into_iter()
            .map(|input| input.prompt_id)
            .collect();
        ids.sort();
        ids
    }

    fn full_read() -> Option<ReferencePrompt> {
        detect_reference_prompt_in_session(
            "claude",
            CLAUDE_QUESTION,
            &ReferencePromptSession::default(),
        )
    }

    /// The card's content id, the later asking's public id, and the journaled row that names it.
    fn restart_case() -> (String, String, NewPendingInput) {
        let content = full_read().expect("a claude card").id;
        let later = format!("{content}{REFERENCE_PROMPT_OCCURRENCE_SEPARATOR}1");
        (
            content.clone(),
            later.clone(),
            later_occurrence(RESTART_SESSION, RESTART_REVISION, later),
        )
    }

    #[tokio::test]
    async fn a_restarted_daemon_restores_the_journaled_later_occurrence_on_a_full_read() {
        let (content, later, _) = restart_case();
        let row = later_occurrence(RESTART_PROCESS_SESSION, RESTART_REVISION, later.clone());
        let root = tempfile::tempdir().expect("tempdir");
        let services = restart_services(root.path(), vec![row]).await;
        let journal = &services.workspaces.journal;
        let stored = crate::agent_control::pending_input::get_for_session(
            journal,
            &later,
            RESTART_PROCESS_SESSION,
        )
        .expect("the journal reopens");
        let stored = match stored {
            crate::agent_control::pending_input::PendingInputEntry::Owned(stored) => *stored,
            other => panic!("this pane owns the row it wrote, got {other:?}"),
        };
        assert_eq!(
            stored.prompt_id, later,
            "the later occurrence is on disk under its own id"
        );
        assert_eq!(stored.screen_revision, RESTART_REVISION);
        assert!(stored.is_open());
        let state = restart_gateway(Some(services));

        let prompt = reference_prompt_occurrence_after_restart(
            &state,
            RESTART_PROCESS_SESSION,
            full_read(),
            RESTART_REVISION,
        )
        .await
        .expect("the journal reopens")
        .expect("the pane still shows the card");

        assert_eq!(
            prompt.id, later,
            "the persisted asking is the one on screen"
        );
        assert_eq!(
            reference_prompt_current_id(RESTART_PROCESS_SESSION, &content),
            prompt.id,
            "the pre-write occurrence check agrees with the id the read returned"
        );
        assert_ne!(
            reference_prompt_current_id(RESTART_PROCESS_SESSION, &content),
            content,
            "the earlier asking's id is not what stands between a stale answer and this one"
        );
    }

    #[tokio::test]
    async fn a_full_read_that_matches_no_trusted_row_keeps_the_first_asking() {
        let (content, later, row) = restart_case();
        for (label, rows, session, revision) in [
            (
                "another pane",
                vec![later_occurrence(
                    "sess-other-pane",
                    RESTART_REVISION,
                    later.clone(),
                )],
                RESTART_SESSION,
                RESTART_REVISION,
            ),
            (
                "another screen",
                vec![later_occurrence(
                    RESTART_SESSION,
                    "rev-other-screen",
                    later.clone(),
                )],
                RESTART_SESSION,
                RESTART_REVISION,
            ),
            (
                "the earlier asking",
                vec![later_occurrence(
                    RESTART_SESSION,
                    RESTART_REVISION,
                    content.clone(),
                )],
                RESTART_SESSION,
                RESTART_REVISION,
            ),
            (
                "another screen than the read",
                vec![row.clone()],
                RESTART_SESSION,
                "rev-restart-2",
            ),
        ] {
            let root = tempfile::tempdir().expect("tempdir");
            let services = restart_services(root.path(), rows).await;
            let state = restart_gateway(Some(services));
            let ledger = fresh_ledger();

            let prompt = reference_prompt_occurrence_after_restart_in(
                &ledger,
                &state,
                session,
                full_read(),
                revision,
            )
            .await
            .expect("the journal is readable")
            .expect("the pane still shows the card");

            assert_eq!(
                prompt.id, content,
                "{label} is not evidence about this asking"
            );
            assert_eq!(
                reference_prompt_current_id_in(&ledger, session, &content),
                prompt.id,
                "{label}: the pre-write check agrees"
            );
        }
    }

    #[tokio::test]
    async fn two_open_askings_refuse_the_read_and_leave_both_rows_alone() {
        let (content, later, row) = restart_case();
        let second = format!("{content}{REFERENCE_PROMPT_OCCURRENCE_SEPARATOR}2");
        let cases = [
            (
                "the first asking beside the later one",
                vec![
                    later_occurrence(RESTART_SESSION, RESTART_REVISION, content.clone()),
                    row.clone(),
                ],
                [content.clone(), later.clone()],
            ),
            (
                "two later askings",
                vec![
                    row.clone(),
                    later_occurrence(RESTART_SESSION, RESTART_REVISION, second.clone()),
                ],
                [later.clone(), second.clone()],
            ),
        ];
        for (label, rows, expected) in cases {
            let root = tempfile::tempdir().expect("tempdir");
            let services = restart_services(root.path(), rows).await;
            let journal_path = root.path().join("machine-operations.v1.json");
            let before = open_ids_read_back_from_disk(&journal_path);
            assert_eq!(
                before.len(),
                2,
                "{label}: precondition, two askings are open"
            );
            assert!(
                expected.iter().all(|id| before.contains(id)),
                "{label}: {before:?}"
            );
            let state = restart_gateway(Some(Arc::clone(&services)));
            let ledger = fresh_ledger();

            let refused = reference_prompt_occurrence_after_restart_in(
                &ledger,
                &state,
                RESTART_SESSION,
                full_read(),
                RESTART_REVISION,
            )
            .await;

            let error = refused.expect_err("two open askings are not one asking on screen");
            assert_eq!(
                error.code,
                ScopeErrorCode::RequestConflict,
                "{label}: {error:?}"
            );
            assert_eq!(
                reference_prompt_current_id_in(&ledger, RESTART_SESSION, &content),
                content,
                "{label}: a refused read exposes no asking, not even the first one"
            );
            assert_eq!(
                open_ids_read_back_from_disk(&journal_path),
                before,
                "{label}: a refused read writes nothing durably, so no third asking is minted"
            );
        }
    }

    #[tokio::test]
    async fn an_unreadable_journal_is_refused_instead_of_becoming_a_new_asking() {
        let (content, later, _) = restart_case();
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            root.path().join("machine-operations.v1.json"),
            b"{not a store",
        )
        .expect("the journal path is writable");
        let services = restart_services(root.path(), vec![]).await;
        let state = restart_gateway(Some(services));
        let ledger = fresh_ledger();

        let refused = reference_prompt_occurrence_after_restart_in(
            &ledger,
            &state,
            RESTART_SESSION,
            full_read(),
            RESTART_REVISION,
        )
        .await;

        let error = refused.expect_err("an unreadable journal cannot restore an asking");
        assert_eq!(error.code, ScopeErrorCode::InventoryIncomplete, "{error:?}");
        assert_eq!(
            reference_prompt_current_id_in(&ledger, RESTART_SESSION, &content),
            content,
            "{later} is not claimed out of a journal that could not be read"
        );
    }

    #[tokio::test]
    async fn an_in_process_occurrence_is_never_pushed_back_by_the_journal() {
        let (content, later, row) = restart_case();
        let root = tempfile::tempdir().expect("tempdir");
        let services = restart_services(root.path(), vec![row]).await;
        let state = restart_gateway(Some(services));
        let ledger = fresh_ledger();

        for revision in ["rev-answer-1", "rev-answer-2"] {
            let seen =
                reference_prompt_occurrence_in(&ledger, RESTART_SESSION, full_read(), revision)
                    .expect("listed");
            mark_reference_prompt_answered_in(&ledger, RESTART_SESSION, &seen.id, revision);
            assert!(
                reference_prompt_occurrence_in(&ledger, RESTART_SESSION, None, "rev-working")
                    .is_none(),
                "the card left the pane after it was answered on {revision}"
            );
        }
        let ahead = format!("{content}{REFERENCE_PROMPT_OCCURRENCE_SEPARATOR}2");
        assert_eq!(
            reference_prompt_occurrence_in(&ledger, RESTART_SESSION, full_read(), RESTART_REVISION)
                .expect("listed again")
                .id,
            ahead,
            "precondition: this process is ahead of the journaled {later}"
        );

        let prompt = reference_prompt_occurrence_after_restart_in(
            &ledger,
            &state,
            RESTART_SESSION,
            full_read(),
            RESTART_REVISION,
        )
        .await
        .expect("the journal is readable")
        .expect("still shown");

        assert_eq!(
            prompt.id, ahead,
            "the journal is behind this process: {later}"
        );
        assert_eq!(
            reference_prompt_current_id_in(&ledger, RESTART_SESSION, &content),
            ahead
        );
    }

    #[tokio::test]
    async fn a_gateway_with_no_journal_and_a_missing_card_keep_the_plain_occurrence() {
        let (content, _, _) = restart_case();
        let bare = restart_gateway(None);
        let ledger = fresh_ledger();
        assert_eq!(
            reference_prompt_occurrence_after_restart_in(
                &ledger,
                &bare,
                RESTART_SESSION,
                full_read(),
                RESTART_REVISION,
            )
            .await
            .expect("a gateway with no journal is not an error")
            .map(|prompt| prompt.id),
            Some(content.clone()),
            "a caller with no journal keeps the previous behaviour"
        );

        let root = tempfile::tempdir().expect("tempdir");
        let (_, later, row) = restart_case();
        let services = restart_services(root.path(), vec![row]).await;
        let state = restart_gateway(Some(services));
        let ledger = fresh_ledger();
        assert!(reference_prompt_occurrence_after_restart_in(
            &ledger,
            &state,
            RESTART_SESSION,
            None,
            RESTART_REVISION,
        )
        .await
        .expect("a screen with no card is not an error")
        .is_none());
        assert_eq!(
            reference_prompt_current_id_in(&ledger, RESTART_SESSION, &content),
            content,
            "a read that found no card seeds nothing, so {later} stays unclaimed"
        );
    }
}
