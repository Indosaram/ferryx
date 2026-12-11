//! Agent reports are hints; only the PTY owner can admit provider metadata.
use crate::daemon::{
    protocol::{AgentProviderSession, AgentStateReport, DaemonRequest, DaemonResponse, TerminalStartup},
    session_service::{DaemonSessionService, ProviderSessionClaimKey},
};
use crate::remote::machine_protocol::{RemoteTerminalTarget, Session};
use std::sync::Arc;

/// Removes `transcript_path` before a `MachineSessionMetadata` request is forwarded.
///
/// A pre-upgrade peer rejects any path-bearing provider in its own admission (the old
/// `AGENT_RESUME_INVALID` check), and it has no process walk that could justify the path. An
/// upgraded owner is the only one allowed to see a path, so the forwarding side strips it here.
pub(crate) fn strip_path_for_legacy_peer(mut report: AgentStateReport) -> AgentStateReport {
    if let Some(provider) = report.provider_session.as_mut() {
        provider.transcript_path = None;
    }
    report
}

impl DaemonSessionService {
    /// Local authenticated IPC only: no HTTP metadata mutation surface exists.
    pub async fn validate_machine_agent_report(
        self: &Arc<Self>,
        target: RemoteTerminalTarget,
        report: AgentStateReport,
    ) -> Result<Session, String> {
        if report.session_id != target.session_id {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        if let Some(peer) = self
            .session_router
            .find_legacy_peer_for_session(&target.session_id)
        {
            let response = peer
                .send_request(&DaemonRequest::MachineSessionMetadata {
                    target: target.clone(),
                    report: strip_path_for_legacy_peer(report),
                })
                .await
                .map_err(|_| "HOST_UNAVAILABLE")?;
            return match response {
                DaemonResponse::MachineSessionDetailOk {
                    detail: crate::remote::machine_protocol::SessionDetail::Running { session },
                } if session.target == target => Ok(session),
                DaemonResponse::Error { message, .. } => Err(message),
                _ => Err("MACHINE_OWNER_UNSUPPORTED".into()),
            };
        }
        let owner = self.clone();
        crate::ipc::run_blocking(move || {
            owner
                .admit_agent_report(&target, &report)
                .map_err(crate::ipc::IpcError::internal)
        })
        .await
        .map_err(|error| error.to_string())
    }

    fn admit_agent_report(
        &self,
        target: &RemoteTerminalTarget,
        report: &AgentStateReport,
    ) -> Result<Session, String> {
        {
            let metadata = self.session_metadata.read();
            let session = metadata
                .get(&target.session_id)
                .and_then(|meta| meta.machine_session.as_ref())
                .ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
        }
        let agent = report.agent.as_deref().ok_or("AGENT_RESUME_UNSUPPORTED")?;
        if !crate::terminal::resume_cwd::machine_admits_agent(agent) {
            return Err("AGENT_RESUME_UNSUPPORTED".into());
        }
        let reported_provider = report
            .provider_session
            .as_ref()
            .ok_or("AGENT_RESUME_INVALID")?;
        let pty = self
            .terminal_service
            .get_session(&target.session_id)
            .ok_or("SESSION_EXPIRED")?;
        let pid = pty.pid().ok_or("SESSION_EXPIRED")?;
        // Derive the identity before judging the report, because the proof needs the PTY and a
        // path-bearing provider may be legitimate on a pane whose owner is `mhc` (a peer that could
        // not classify `maho` forwards the report unmodified).
        let owner = crate::ipc::agents::prove_pane_owner(pid);
        let owned_provider;
        let provider = if reported_provider.transcript_path.is_some() {
            // Nothing but an `mhc` owner justifies a path: that owner re-admits the report pathless
            // and proves the store against the pane's own cwd below. Any other owner keeps the
            // refusal, so a path is never accepted on the strength of the report alone.
            if !matches!(owner, crate::agent_detect::OwnerProof::Mhc) {
                return Err("AGENT_RESUME_INVALID".into());
            }
            owned_provider = AgentProviderSession {
                launcher: reported_provider.launcher,
                key: reported_provider.key,
                id: reported_provider.id.clone(),
                transcript_path: None,
            };
            &owned_provider
        } else {
            reported_provider
        };
        match crate::ipc::agents::discover_agent_session(pid, agent)
            .and_then(|(found, source)| crate::daemon::server::binding_discovery(agent, found, source))
        {
            Some(discovered) if provider.id != discovered => {
                return Err("AGENT_PROVIDER_MISMATCH".into());
            }
            Some(_) => {}
            // claude keeps no process-bound record of a fresh session (no open transcript, no id
            // in argv). Its proof is then the store-cwd check below, which it always gets because
            // it is not in MACHINE_RESUME_NO_CWD_PROOF.
            None if crate::daemon::server::provider_has_no_process_bound_session(agent, provider) => {}
            None => return Err("AGENT_PROVIDER_UNVERIFIED".into()),
        }
        crate::terminal::shell::resolve_agent_resume_plan(agent, provider)
            .map_err(|_| "AGENT_RESUME_INVALID")?;
        let startup = TerminalStartup::AgentResume {
            agent_type: agent.into(),
            provider_session: provider.clone(),
        };
        let cwd = crate::ipc::terminal::process_cwd(pid).ok_or("CWD_UNAVAILABLE")?;
        if agent == "omo" {
            let transcript_cwd =
                crate::terminal::resume_cwd::resolve_agent_resume_cwd(Some(&startup))
                    .map_err(|_| "AGENT_TRANSCRIPT_UNVERIFIED")?
                    .ok_or("AGENT_TRANSCRIPT_UNVERIFIED")?;
            if std::fs::canonicalize(transcript_cwd).map_err(|_| "AGENT_TRANSCRIPT_UNVERIFIED")?
                != cwd
            {
                return Err("AGENT_CWD_MISMATCH".into());
            }
        } else if crate::terminal::resume_cwd::machine_spawn_admits_agent(agent) {
            // Every other family whose store records a cwd gets the same proof, read through the
            // resume-cwd lookup a remote spawn uses: the store record for this id must name the
            // pane's own directory. copilot is the exception: its store writes no cwd
            // (`MACHINE_RESUME_NO_CWD_PROOF`), so there is nothing to compare; it is published on
            // the process-discovery proof alone and a remote spawn of it stays refused.
            crate::terminal::resume_cwd::verify_machine_resume_cwd(agent, provider, &cwd)
                .map_err(|code| code.to_string())?;
        }
        let claim =
            ProviderSessionClaimKey::from_startup(Some(&startup)).ok_or("AGENT_RESUME_INVALID")?;
        // Revalidate after discovery; use the spawn/catalog lock order.
        let _workspace_gate = self.workspace_service.mutation_gate.lock();
        let previous = {
            let metadata = self.session_metadata.read();
            let meta = metadata
                .get(&target.session_id)
                .ok_or("SESSION_EXPIRED")?;
            let session = meta.machine_session.as_ref().ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            session.clone()
        };
        let mut updated = previous.clone();
        if !self
            .workspace_service
            .catalog
            .lock()
            .as_ref()
            .map_err(Clone::clone)?
            .workspaces
            .contains_key(&updated.workspace_id)
        {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        updated.agent_type = Some(agent.into());
        updated.provider_session = Some(provider.clone());
        updated.cwd = cwd.to_str().ok_or("INVALID_PATH")?.into();
        if updated == previous {
            {
                let claims = self.provider_session_claims.lock();
                if claims
                    .get(&claim)
                    .is_some_and(|owner| owner != &target.session_id)
                {
                    return Err("AGENT_SESSION_CONFLICT".into());
                }
            }
            if !matches!(
                pty.state(),
                crate::terminal::PtySessionState::Running
                    | crate::terminal::PtySessionState::Starting
            ) {
                return Err("SESSION_EXPIRED".into());
            }
            let metadata = self.session_metadata.read();
            let meta = metadata
                .get(&target.session_id)
                .ok_or("SESSION_EXPIRED")?;
            let session = meta.machine_session.as_ref().ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            return Ok(session.clone());
        }
        {
            let claims = self.provider_session_claims.lock();
            if claims
                .get(&claim)
                .is_some_and(|owner| owner != &target.session_id)
            {
                return Err("AGENT_SESSION_CONFLICT".into());
            }
        }
        if !matches!(
            pty.state(),
            crate::terminal::PtySessionState::Running | crate::terminal::PtySessionState::Starting
        ) {
            return Err("SESSION_EXPIRED".into());
        }
        let Some((committed, revision)) = self
            .workspace_service
            .journal
            .update_session_metadata(&updated)?
        else {
            let metadata = self.session_metadata.read();
            let meta = metadata
                .get(&target.session_id)
                .ok_or("SESSION_EXPIRED")?;
            let session = meta.machine_session.as_ref().ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            return Ok(session.clone());
        };
        let metadata = self.session_metadata.read();
        let meta = metadata
            .get(&target.session_id)
            .ok_or("SESSION_EXPIRED")?;
        let session = meta.machine_session.as_ref().ok_or("SESSION_NOT_FOUND")?;
        if session.target != *target {
            return Err("STALE_EPOCH".into());
        }
        if meta.workspace_id != committed.workspace_id
            || meta.worktree.as_ref().map(|w| (&w.ws_id, &w.slug))
                != committed.worktree.as_ref().map(|w| (&w.ws_id, &w.slug))
        {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        drop(metadata);
        if !matches!(
            pty.state(),
            crate::terminal::PtySessionState::Starting
                | crate::terminal::PtySessionState::Running
        ) {
            return Err("SESSION_EXPIRED".into());
        }
        {
            let mut metadata = self.session_metadata.write();
            let meta = metadata
                .get_mut(&target.session_id)
                .ok_or("SESSION_EXPIRED")?;
            let session = meta.machine_session.as_mut().ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            if !matches!(
                pty.state(),
                crate::terminal::PtySessionState::Running
                    | crate::terminal::PtySessionState::Starting
            ) {
                return Err("SESSION_EXPIRED".into());
            }
            let mut claims = self.provider_session_claims.lock();
            if claims
                .get(&claim)
                .is_some_and(|owner| owner != &target.session_id)
            {
                return Err("AGENT_SESSION_CONFLICT".into());
            }
            if let Some(previous) = &meta.provider_claim {
                claims.remove(previous);
            }
            claims.insert(claim.clone(), target.session_id.clone());
            meta.provider_claim = Some(claim);
            meta.cwd = cwd.clone();
            *session = committed.clone();
        }
        self.workspace_service.machine_events.publish_revision(
            revision.0,
            "sessionMetadataChanged",
            Some(&committed.workspace_id),
            Some(&target.session_id),
            serde_json::json!(committed),
        );
        Ok(committed)
    }
}

#[cfg(test)]
mod tests {
    use crate::terminal::resume_cwd::machine_admits_agent;

    /// A path a pre-upgrade peer would reject must not reach it.
    ///
    /// The old peer still runs its own `AGENT_RESUME_INVALID` check on any path-bearing provider
    /// and has no process walk to justify the path, so forwarding the unmodified report turns a
    /// legitimate report into a refusal on exactly the route this fix exists to repair.
    #[test]
    fn a_forwarded_report_carries_no_path_for_a_legacy_peer() {
        let report = crate::daemon::protocol::AgentStateReport {
            session_id: "s".into(),
            state: "idle".into(),
            agent: Some("maho".into()),
            provider_session: Some(crate::daemon::protocol::AgentProviderSession {
                launcher: Some(crate::daemon::protocol::AgentLauncher::Mhc),
                key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
                id: "abc".into(),
                transcript_path: Some("/tmp/elsewhere/abc.jsonl".into()),
            }),
            detail: None,
            files: None,
            last_action: None,
            degraded_policy_reason: None,
        };
        let stripped = super::strip_path_for_legacy_peer(report);
        let provider = stripped.provider_session.expect("the provider survives");
        assert!(provider.transcript_path.is_none());
        // Everything a legacy peer does understand is untouched.
        assert_eq!(provider.id, "abc");
        assert_eq!(
            provider.launcher,
            Some(crate::daemon::protocol::AgentLauncher::Mhc)
        );
        assert_eq!(stripped.agent.as_deref(), Some("maho"));
    }

    /// The strip must not invent a provider on a report that carries none.
    #[test]
    fn a_forwarded_report_without_a_provider_stays_without_one() {
        let report = crate::daemon::protocol::AgentStateReport {
            session_id: "s".into(),
            state: "idle".into(),
            agent: None,
            provider_session: None,
            detail: None,
            files: None,
            last_action: None,
            degraded_policy_reason: None,
        };
        assert!(super::strip_path_for_legacy_peer(report)
            .provider_session
            .is_none());
    }

    #[test]
    fn machine_admission_covers_process_bound_discovery_only() {
        for agent in [
            "omo",
            "claude",
            "codex",
            "copilot",
            "cursor",
            "cursor-agent",
            "kimi",
            "gjc",
            "omp",
            "grok",
            "droid",
            "cline",
            "crush",
        ] {
            assert!(machine_admits_agent(agent), "{agent} must be admitted");
        }
        // CWD/newest-transcript guesses, and agents with no discovery adapter at all.
        for agent in ["antigravity", "opencode", "pi", "aider", ""] {
            assert!(!machine_admits_agent(agent), "{agent} must stay unsupported");
        }
    }
}
