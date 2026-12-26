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

pub async fn reference_prompt_occurrence_after_restart_in(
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

