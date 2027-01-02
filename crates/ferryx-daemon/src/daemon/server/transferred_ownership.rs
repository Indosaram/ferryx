//! Commit decisions, rollback and release of sessions transferred during a handover.

use super::*;

#[cfg(any(unix, feature = "test-support"))]
pub async fn rollback_transferred_readers<R, A, D>(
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
///
/// A shell that the remote gateway started for a daemon without any session belongs to no project:
/// the predecessor declares no workspace and exports no record. It is taken over as it is, because
/// refusing it ends the whole handover, and no later one could pass either while that shell runs.
#[cfg(any(unix, feature = "test-support"))]
pub fn adopt_transferred_ownership(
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
        if exported.is_none() && declared.worktree.is_none() {
            return Ok(());
        }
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

/// How long a handover may spend on [`described_conversations`].
#[cfg(unix)]
const DESCRIBE_CONVERSATIONS_WAIT: Duration = Duration::from_secs(3);

/// The conversation the predecessor shows for each of `sessions`, asked before the transfer: a
/// daemon from before the commit record carried them answers this, but not whether it only read
/// an id from the agent's launch arguments ([`DaemonServer::adopt_described_conversations`]
/// decides that). All sessions are asked at once; one it does not answer for in time is left out.
#[cfg(unix)]
pub async fn described_conversations(
    predecessor: &crate::daemon::proxy::LegacyPeer,
    sessions: &[String],
) -> Vec<crate::daemon::agent_state::LearnedConversation> {
    use crate::remote::machine_protocol::SessionDetail;

    let deadline = tokio::time::Instant::now() + DESCRIBE_CONVERSATIONS_WAIT;
    let asked = sessions.iter().map(|session_id| async move {
        let detail = DaemonSessionService::legacy_peer_machine_detail(predecessor, session_id);
        let Ok(detail) = tokio::time::timeout_at(deadline, detail).await else {
            tracing::warn!(%session_id, "The predecessor did not name a conversation in time");
            return None;
        };
        let Ok(SessionDetail::Running { session }) = detail else {
            return None;
        };
        Some(crate::daemon::agent_state::LearnedConversation {
            session_id: session_id.clone(),
            agent: session.agent_type,
            provider_session: session.provider_session?,
            released: false,
            reported_state: None,
        })
    });
    let described = futures_util::future::join_all(asked).await;
    described.into_iter().flatten().collect()
}

impl DaemonServer {
    /// Every pane running at startup is one an earlier daemon started (handed over or adopted).
    /// Its agent may have been idle for long, and no new report of that idle comes. It came after
    /// the observers were installed, so nothing reads its state until it is watched here.
    pub fn follow_adopted_panes(&self) {
        for session_id in self.terminal_service.list_sessions() {
            self.remote_state.agent_events.note_adopted(&session_id);
            self.session_service.watch_agent_session(&session_id);
        }
    }

    /// Takes over the conversations an older predecessor showed ([`described_conversations`]) for
    /// the sessions this daemon now owns, after those its commit record named. Taken only while
    /// the agent runs without that id in its launch arguments: then the predecessor learned it
    /// from the agent, where an id the arguments do name may be one the agent has left.
    pub async fn adopt_described_conversations(
        &self,
        described: Vec<crate::daemon::agent_state::LearnedConversation>,
    ) {
        let states = self.session_service.agent_state_hub();
        let pty = self.terminal_service.pty_manager();
        let candidates: Vec<_> = described
            .into_iter()
            .filter(|one| {
                states
                    .retained_state(&one.session_id)
                    .is_none_or(|state| state.provider_session.is_none())
            })
            .filter_map(|one| {
                let pid = pty.get_session(&one.session_id)?.pid()?;
                let pane = (pid, one.agent.clone()?, one.provider_session.id.clone());
                Some((pane, one))
            })
            .collect();
        if candidates.is_empty() {
            return;
        }
        let learned = ferryx_foundation::blocking::run_blocking(move || {
            let (panes, conversations): (Vec<_>, Vec<_>) = candidates.into_iter().unzip();
            let learned = ferryx_scope::agent_discovery::ids_learned_after_launch(&panes);
            Ok(conversations
                .into_iter()
                .zip(learned)
                .filter_map(|(conversation, learned)| learned.then_some(conversation))
                .collect::<Vec<_>>())
        })
        .await;
        match learned {
            Ok(conversations) => self.adopt_learned_conversations(conversations),
            Err(error) => {
                tracing::warn!(%error, "Could not check the conversations the predecessor showed");
            }
        }
    }

    /// Takes over the conversations the committed predecessor learned from the agents of the
    /// sessions this daemon now owns. The predecessor still reports those it retained.
    pub fn adopt_learned_conversations(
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

/// Asks the predecessor to commit, and asks again at once while it refuses only because requests
/// were still in flight after its [`COMMIT_DRAIN_DEADLINE`](crate::daemon::handover::COMMIT_DRAIN_DEADLINE).
///
/// An older predecessor counts a poll its own app keeps open at a paired computer among them
/// (`pairedHostOperation` with `afterRevision`), which stays open for 25 s and is opened again
/// right after. It admits none while it waits, so asked without a
/// pause it runs out of them; asked some time later it finds new ones, and is never updated.
/// `in_time` tells whether the handover request still stands for one more wait.
#[cfg(any(unix, feature = "test-support"))]
pub async fn ask_to_commit<Fut>(
    mut ask: impl FnMut() -> Fut,
    in_time: impl Fn() -> bool,
) -> Result<DaemonResponse, String>
where
    Fut: std::future::Future<Output = Result<DaemonResponse, String>>,
{
    loop {
        let asked_at = tokio::time::Instant::now();
        let answer = ask().await?;
        let waited_in_vain = asked_at.elapsed() >= crate::daemon::handover::COMMIT_DRAIN_DEADLINE
            && matches!(&answer, DaemonResponse::HandoverRejected { reason }
                if crate::daemon::handover::is_spawn_gate_busy(reason));
        if !waited_in_vain || !in_time() {
            return Ok(answer);
        }
        tracing::info!(
            target: crate::daemon::logging::HANDOVER_TARGET,
            "The predecessor still serves requests; asking it to commit again"
        );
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
#[cfg(any(unix, feature = "test-support"))]
pub async fn release_after_unconfirmed_commit<R, A>(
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
#[cfg(any(unix, feature = "test-support"))]
pub fn release_adopted_ownership(metadata: &RwLock<SessionMetaTable>, session_ids: &[String]) {
    let mut records = metadata.write();
    for session_id in session_ids {
        records.remove(session_id);
    }
}
