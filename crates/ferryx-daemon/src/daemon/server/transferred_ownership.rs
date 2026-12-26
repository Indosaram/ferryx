//! Commit decisions, rollback and release of sessions transferred during a handover.

use super::*;

#[cfg(any(unix, test, feature = "test-support"))]
pub(super) async fn rollback_transferred_readers<R, A, D>(
    relinquish: R,
    abort: impl FnOnce() -> A,
    decision: impl FnOnce() -> D,
) -> Result<(), String>
where
    R: std::future::Future<Output = Result<(), String>>,
    A: std::future::Future<Output = Result<DaemonResponse, String>>,
    D: std::future::Future<
        Output = Result<Option<crate::daemon::handover_transaction::HandoverState>, String>,
    >,
{
    relinquish.await?;
    match abort().await {
        Ok(DaemonResponse::AbortHandoverOk) => Ok(()),
        response => match decision().await? {
            Some(crate::daemon::handover_transaction::HandoverState::Active) => Ok(()),
            _ => Err(format!(
                "Abort decision is unconfirmed: {response:?}; predecessor must not resume"
            )),
        },
    }
}

/// Installs the ownership record a predecessor exported for one session, after proving that the
/// record agrees with the predecessor's own describe answer.
///
/// The successor has never spawned this session, so its own registry can never be the authority
/// for it: the exported record is the only carrier of the workspace/worktree identity and of the
/// client-request ownership a transferred session keeps, and installing it is what makes this
/// daemon an authoritative owner *before* it takes the PTY master. A record that disagrees with the
/// predecessor's declaration, or is missing, refuses the session so the predecessor keeps it.
#[cfg(any(unix, test, feature = "test-support"))]
pub(super) fn adopt_transferred_ownership(
    metadata: &RwLock<SessionMetaTable>,
    session_id: &str,
    declared: &DaemonSessionDetails,
    exported: Option<serde_json::Value>,
) -> Result<(), String> {
    if declared.incarnation.as_deref().is_none_or(str::is_empty) {
        return Err(format!(
            "Predecessor declares no lifetime incarnation for '{session_id}'; source retained"
        ));
    }
    let Some(workspace_id) = declared.workspace_id.as_deref().filter(|id| !id.is_empty()) else {
        return Err(format!(
            "Missing authoritative workspace owner of '{session_id}'"
        ));
    };
    let Some(exported) = exported else {
        return Err(format!(
            "Predecessor exported no authoritative owner record for '{session_id}'; source retained"
        ));
    };
    let owner: StoredSessionMeta = serde_json::from_value(exported).map_err(|error| {
        format!("Predecessor exported an unreadable owner record for '{session_id}': {error}")
    })?;
    if owner.workspace_id != workspace_id || owner.worktree != declared.worktree {
        return Err(format!(
            "Export workspace domain does not match the predecessor's declaration for '{session_id}'; source retained"
        ));
    }
    metadata.write().insert(session_id.to_owned(), owner);
    Ok(())
}

impl DaemonServer {
    /// Takes over the conversations the committed predecessor learned from the agents of the
    /// sessions this daemon now owns. The predecessor still reports those it retained.
    pub(super) fn adopt_learned_conversations(
        &self,
        conversations: Vec<crate::daemon::agent_state::LearnedConversation>,
    ) {
        let owned: std::collections::HashSet<String> =
            self.terminal_service.list_sessions().into_iter().collect();
        let states = self.session_service.agent_state_hub();
        for conversation in conversations {
            if owned.contains(&conversation.session_id) {
                states.adopt_learned(conversation);
            }
        }
    }
}

/// The predecessor's decision after a CommitHandover that failed. When its answer was lost, the
/// predecessor may still be draining or writing the decision, and reading "no decision" then
/// would make this candidate abort a commit that is about to land: both daemons would then give
/// the sessions up. So a lost answer re-reads the record, bounded by the predecessor's own drain
/// and reply deadlines; an explicit refusal is final at once.
#[cfg(unix)]
pub(super) async fn await_commit_decision(
    legacy_path: &Path,
    reply_lost: bool,
) -> Result<Option<crate::daemon::handover_transaction::HandoverState>, String> {
    let deadline = tokio::time::Instant::now()
        + if reply_lost {
            crate::daemon::handover::COMMIT_DRAIN_DEADLINE
                + crate::daemon::handover::COMMIT_REPLY_DEADLINE
        } else {
            Duration::ZERO
        };
    loop {
        let path = legacy_path.to_path_buf();
        let decision = ferryx_foundation::blocking::run_blocking(move || {
            HandoverManager::recorded_decision(&path)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| error.to_string())?;
        if decision.is_some() || tokio::time::Instant::now() >= deadline {
            return Ok(decision);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Rolls back a handover whose CommitHandover did not land (the predecessor recorded no
/// retirement): the adopted sessions are relinquished first, then the predecessor is told to
/// abort. The abort is what resumes the readers it paused for the export; without it the
/// predecessor keeps serving every session with its output frozen.
#[cfg(any(unix, test, feature = "test-support"))]
pub(super) async fn release_after_unconfirmed_commit<R, A>(
    relinquish: R,
    abort: impl FnOnce() -> A,
) -> Result<(), String>
where
    R: std::future::Future<Output = Result<(), String>>,
    A: std::future::Future<Output = Result<DaemonResponse, String>>,
{
    relinquish.await?;
    match abort().await {
        Ok(DaemonResponse::AbortHandoverOk) => {}
        response => tracing::warn!(
            ?response,
            "Predecessor did not confirm AbortHandover after the failed commit"
        ),
    }
    Ok(())
}

/// Drops the ownership records a successor installed for sessions it handed back to the
/// predecessor: a relinquished session must not leave this daemon claiming its workspace.
#[cfg(any(unix, test, feature = "test-support"))]
pub(super) fn release_adopted_ownership(
    metadata: &RwLock<SessionMetaTable>,
    session_ids: &[String],
) {
    let mut records = metadata.write();
    for session_id in session_ids {
        records.remove(session_id);
    }
}
