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
        model: None,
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
        model: None,
    };
    assert!(super::strip_path_for_legacy_peer(report)
        .provider_session
        .is_none());
}

#[test]
fn machine_admission_covers_all_id_only_resumable_families() {
    for agent in [
        "omo",
        "maho",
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
        "antigravity",
        "opencode",
    ] {
        assert!(machine_admits_agent(agent), "{agent} must be admitted");
    }
    // Transcript-path-only (`pi`) and non-resumable agents stay out of id-only machine admission.
    for agent in ["pi", "aider", ""] {
        assert!(
            !machine_admits_agent(agent),
            "{agent} must stay unsupported"
        );
    }
}

fn report_with(
    files: Option<Vec<String>>,
    last_action: Option<String>,
    degraded_policy_reason: Option<String>,
) -> crate::daemon::protocol::AgentStateReport {
    crate::daemon::protocol::AgentStateReport {
        session_id: "s".into(),
        state: "working".into(),
        agent: Some("claude".into()),
        provider_session: None,
        detail: None,
        files,
        last_action,
        degraded_policy_reason,
        model: None,
    }
}

#[test]
fn a_report_observation_is_bounded_and_absent_for_older_reporters() {
    use super::AgentReportObservation;
    assert_eq!(
        AgentReportObservation::from_report(&report_with(None, None, None)),
        None
    );
    assert_eq!(
        AgentReportObservation::from_report(&report_with(
            Some(vec![" ".into()]),
            Some("  ".into()),
            None
        )),
        None
    );
    let mut files: Vec<String> = (0..40).map(|index| format!("src/f{index}.rs")).collect();
    files.insert(1, "src/f0.rs".into());
    let observation = AgentReportObservation::from_report(&report_with(
        Some(files),
        Some("x".repeat(900)),
        Some("SNAPSHOT_PARSE_ERROR".into()),
    ))
    .unwrap();
    // Clamped to the wire bound first, then de-duplicated.
    assert_eq!(
        observation.files.len(),
        crate::daemon::protocol::AGENT_STATE_REPORT_MAX_FILES - 1
    );
    assert_eq!(
        observation.files[..2],
        ["src/f0.rs".to_string(), "src/f1.rs".to_string()]
    );
    assert_eq!(
        observation.last_action.unwrap().chars().count(),
        crate::daemon::protocol::AGENT_STATE_REPORT_MAX_TEXT_CHARS
    );
    assert_eq!(
        observation.degraded_policy_reason.as_deref(),
        Some("SNAPSHOT_PARSE_ERROR")
    );
}

#[test]
fn session_file_edits_keep_the_newest_five_hundred() {
    use super::{record_session_file_edits, MAX_SESSION_FILE_EDITS};
    let mut state = crate::remote::companion_state::CompanionState::default();
    assert_eq!(
        record_session_file_edits(&mut state, "s", &[], "token", 1),
        0
    );
    assert!(state.session_file_edits.is_empty(), "no edits, no entry");
    let first: Vec<String> = (0..MAX_SESSION_FILE_EDITS - 1)
        .map(|index| format!("old{index}.rs"))
        .collect();
    assert_eq!(
        record_session_file_edits(&mut state, "s", &first, "token", 1),
        first.len()
    );
    let latest = vec!["a.rs".to_string(), "b.rs".to_string(), "c.rs".to_string()];
    record_session_file_edits(&mut state, "s", &latest, "token-2", 2);
    record_session_file_edits(&mut state, "other", &latest, "token-3", 3);
    let edits = &state.session_file_edits["s"];
    assert_eq!(edits.len(), MAX_SESSION_FILE_EDITS);
    assert_eq!(edits[0].path, "old2.rs", "the two oldest stamps fell off");
    let last = edits.last().unwrap();
    assert_eq!(
        (
            last.path.as_str(),
            last.attribution_token.as_str(),
            last.edited_at_ms
        ),
        ("c.rs", "token-2", 2)
    );
    assert_eq!(
        state.session_file_edits["other"].len(),
        3,
        "sessions are bounded separately"
    );
}

#[tokio::test]
async fn session_file_edits_persist_through_the_companion_store() {
    use super::{persist_session_file_edits, AgentReportObservation};
    use crate::remote::companion_state::CompanionStateStore;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("team-machine-state.v1.json");
    let observation = AgentReportObservation::from_report(&report_with(
        Some(vec!["src/auth.rs".into()]),
        Some("Edited auth.rs".into()),
        None,
    ))
    .unwrap();
    let added = persist_session_file_edits(path.clone(), "s".into(), &observation, 7)
        .await
        .unwrap();
    assert_eq!(added, 1);
    let stored = CompanionStateStore::open(path.clone())
        .unwrap()
        .snapshot()
        .unwrap();
    let stamp = &stored.session_file_edits["s"][0];
    assert_eq!(
        (stamp.path.as_str(), stamp.edited_at_ms),
        ("src/auth.rs", 7)
    );
    // The stamp names the session's own attribution token, so `ferryx why` can resolve it.
    assert!(crate::attribution::is_attribution_token(
        &stamp.attribution_token
    ));
    assert_eq!(
        stored.attribution_tokens[&stamp.attribution_token].session_id,
        "s"
    );
    let empty = AgentReportObservation {
        last_action: Some("Ran cargo test".into()),
        ..Default::default()
    };
    assert_eq!(
        persist_session_file_edits(path, "s".into(), &empty, 8)
            .await
            .unwrap(),
        0
    );
}

/// What the agent-state ingress hands over once a report's session resolves: the files are
/// stamped (de-duplicated) into the companion store, and nothing is written without a store.
#[tokio::test]
async fn an_ingested_report_line_stamps_its_files_into_the_companion_store() {
    use crate::remote::companion_state::CompanionStateStore;
    let line: crate::daemon::protocol::AgentStateReportLine = serde_json::from_str(
            r#"{"type":"agentState","sessionId":"s","state":"working","files":["a.rs","a.rs","b.rs"],"lastAction":"Edited a.rs","guardEvent":{"eventId":"e","sessionId":"s","action":"deny","summary":"x","decidedAtMs":1}}"#,
        )
        .unwrap();
    assert!(line.guard_event.is_some());
    assert_eq!(line.report.last_action.as_deref(), Some("Edited a.rs"));
    assert_eq!(
        super::DaemonSessionService::record_agent_report_line(line.clone(), None).await,
        Ok(0)
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("team-machine-state.v1.json");
    assert_eq!(
        super::DaemonSessionService::record_agent_report_line(line, Some(path.clone())).await,
        Ok(2)
    );
    let stored = CompanionStateStore::open(path).unwrap().snapshot().unwrap();
    let paths: Vec<&str> = stored.session_file_edits["s"]
        .iter()
        .map(|stamp| stamp.path.as_str())
        .collect();
    assert_eq!(paths, ["a.rs", "b.rs"]);
}
