use super::*;

fn worktree(slug: &str) -> WorktreeIdentity {
    WorktreeIdentity {
        ws_id: "ws-declared".into(),
        slug: slug.into(),
    }
}

fn owner_record(workspace_id: &str, worktree: Option<WorktreeIdentity>) -> StoredSessionMeta {
    StoredSessionMeta {
        created_at_unix_ms: None,
        lineage: None,
        spawned_agent: None,
        continuity_not_saved: false,
        machine_session: None,
        client_request_id: format!("req-{workspace_id}"),
        workspace_id: workspace_id.to_owned(),
        worktree: worktree.clone(),
        cwd: PathBuf::from("/repo"),
        provider_claim: None,
        spawn_fingerprint: SpawnRequestFingerprint {
            workspace_id: workspace_id.to_owned(),
            worktree,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
            provider_claim: None,
            startup: None,
            requested_session_id: None,
        },
        launch_profile: None,
        pane_name: None,
    }
}

fn declared(
    workspace_id: Option<&str>,
    worktree: Option<WorktreeIdentity>,
    incarnation: Option<&str>,
) -> DaemonSessionDetails {
    let mut details =
        DaemonSessionDetails::new(crate::daemon::protocol::DaemonSessionDetailsParams {
            session_id: "session-owned".into(),
            workspace_id: workspace_id.map(str::to_owned),
            worktree,
            cwd: Some("/repo".into()),
            cols: 80,
            rows: 24,
            running: true,
            start_sequence: None,
            end_sequence: None,
            last_output_age_ms: None,
            suspended: false,
        });
    details.incarnation = incarnation.map(str::to_owned);
    details
}

fn metadata() -> RwLock<SessionMetaTable> {
    RwLock::new(SessionMetaTable::default())
}

/// The successor has no record of its own for a session it never spawned, so the record the
/// predecessor exports is the one that must end up owning the session here.
#[test]
fn pane_liveness_adoption_installs_the_exported_owner_record() {
    let metadata = metadata();
    let record = owner_record("ws-declared", None);
    adopt_transferred_ownership(
        &metadata,
        "session-owned",
        &declared(Some("ws-declared"), None, Some("incarnation-a")),
        Some(serde_json::to_value(&record).unwrap()),
    )
    .expect("an exported record that matches the declaration is adopted");
    let installed = metadata
        .read()
        .get("session-owned")
        .cloned()
        .expect("the adopted session must have an authoritative workspace owner");
    assert_eq!(installed.workspace_id, "ws-declared");
    assert_eq!(installed.client_request_id, "req-ws-declared");
}

#[test]
fn pane_liveness_adoption_refuses_a_record_from_another_workspace() {
    let metadata = metadata();
    let result = adopt_transferred_ownership(
        &metadata,
        "session-owned",
        &declared(Some("ws-declared"), None, Some("incarnation-a")),
        Some(serde_json::to_value(owner_record("ws-other", None)).unwrap()),
    );
    assert!(
        result.is_err(),
        "an export outside the declared workspace is refused"
    );
    assert!(
        metadata.read().is_empty(),
        "a refused session must not leave a workspace owner behind"
    );
}

#[test]
fn pane_liveness_adoption_refuses_a_worktree_domain_mismatch() {
    let metadata = metadata();
    let result = adopt_transferred_ownership(
        &metadata,
        "session-owned",
        &declared(
            Some("ws-declared"),
            Some(worktree("main")),
            Some("incarnation-a"),
        ),
        Some(serde_json::to_value(owner_record("ws-declared", Some(worktree("other")))).unwrap()),
    );
    assert!(
        result.is_err(),
        "a different worktree is a different identity domain"
    );
    assert!(metadata.read().is_empty());
}

#[test]
fn pane_liveness_adoption_refuses_a_missing_owner_record() {
    let metadata = metadata();
    let result = adopt_transferred_ownership(
        &metadata,
        "session-owned",
        &declared(Some("ws-declared"), None, Some("incarnation-a")),
        None,
    );
    assert!(
        result.is_err(),
        "a session with no exported record cannot be owned"
    );
    assert!(metadata.read().is_empty());
}

#[test]
fn pane_liveness_adoption_refuses_a_predecessor_without_an_incarnation() {
    let metadata = metadata();
    let result = adopt_transferred_ownership(
        &metadata,
        "session-owned",
        &declared(Some("ws-declared"), None, None),
        Some(serde_json::to_value(owner_record("ws-declared", None)).unwrap()),
    );
    assert!(
        result.is_err(),
        "an unprovable incarnation is not an identity domain"
    );
    assert!(metadata.read().is_empty());
}

#[test]
fn pane_liveness_adoption_refuses_a_declaration_without_a_workspace_owner() {
    let metadata = metadata();
    let result = adopt_transferred_ownership(
        &metadata,
        "session-owned",
        &declared(None, None, Some("incarnation-a")),
        Some(serde_json::to_value(owner_record("ws-declared", None)).unwrap()),
    );
    assert!(
        result.is_err(),
        "a session with no declared workspace owner cannot be adopted"
    );
    assert!(metadata.read().is_empty());
}

/// The remote gateway starts a shell of no project on a daemon without sessions. Refusing it would
/// keep that daemon from ever being updated.
#[test]
fn pane_liveness_adoption_takes_a_session_that_belongs_to_no_project() {
    let metadata = metadata();
    adopt_transferred_ownership(
        &metadata,
        "session-owned",
        &declared(None, None, Some("incarnation-a")),
        None,
    )
    .expect("a session without an owner on either side is adopted as it is");
    assert!(metadata.read().is_empty());
}

/// Relinquishing a session hands it back to the predecessor; keeping the installed record would
/// leave this daemon claiming a workspace it does not own.
#[test]
fn pane_liveness_relinquished_sessions_lose_their_installed_ownership() {
    let metadata = metadata();
    for session in ["session-a", "session-b"] {
        adopt_transferred_ownership(
            &metadata,
            session,
            &declared(Some("ws-declared"), None, Some("incarnation-a")),
            Some(serde_json::to_value(owner_record("ws-declared", None)).unwrap()),
        )
        .unwrap();
    }
    assert_eq!(metadata.read().len(), 2);
    release_adopted_ownership(&metadata, &["session-a".to_string()]);
    let remaining = metadata.read();
    assert!(!remaining.contains_key("session-a"));
    assert!(remaining.contains_key("session-b"));
}

/// An older predecessor refuses a commit after it waited 5 s for the open requests, and opens its
/// gate again. A device's poll stays open for 25 s, so only a successor that asks on gets through.
#[tokio::test(start_paused = true)]
async fn a_commit_outlasts_the_open_polls_of_an_older_predecessor() {
    let polls_end = tokio::time::Instant::now() + std::time::Duration::from_secs(25);
    let ask = || async move {
        let refusal = tokio::time::Instant::now()
            + ferryx_daemon_client::daemon::handover::COMMIT_DRAIN_DEADLINE;
        tokio::time::sleep_until(polls_end.min(refusal)).await;
        Ok(if polls_end <= refusal {
            DaemonResponse::CommitHandoverOk
        } else {
            DaemonResponse::HandoverRejected {
                reason: format!(
                    "{}: in-flight requests",
                    crate::daemon::handover::HANDOVER_BUSY
                ),
            }
        })
    };
    let expires = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let answer = ask_to_commit(ask, || tokio::time::Instant::now() < expires).await;
    assert!(
        matches!(answer, Ok(DaemonResponse::CommitHandoverOk)),
        "{answer:?}"
    );
}

/// Past its expiry a handover request never commits, and a refusal the predecessor gives at once
/// is not one that waiting solves.
#[tokio::test(start_paused = true)]
async fn a_commit_is_not_asked_again_late_or_after_an_immediate_refusal() {
    for (waits, in_time) in [
        (
            ferryx_daemon_client::daemon::handover::COMMIT_DRAIN_DEADLINE,
            false,
        ),
        (std::time::Duration::ZERO, true),
    ] {
        let asked = std::cell::Cell::new(0);
        let answer = ask_to_commit(
            || async {
                asked.set(asked.get() + 1);
                tokio::time::sleep(waits).await;
                Ok(DaemonResponse::HandoverRejected {
                    reason: crate::daemon::handover::HANDOVER_BUSY.into(),
                })
            },
            || in_time,
        )
        .await;
        assert!(matches!(
            answer,
            Ok(DaemonResponse::HandoverRejected { .. })
        ));
        assert_eq!(asked.get(), 1);
    }
}
