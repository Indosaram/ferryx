use super::*;

#[test]
fn a_persons_relayed_words_are_not_supervisor_input() {
    assert!(relayed_from_a_person(Some(
        "slack-approval:local:pane-1:rev-42:prompt-9"
    )));
    assert!(relayed_from_a_person(Some("chat-lane:ledger-1700")));
    assert!(relayed_from_a_person(Some("lane-ledger-owner-msg7")));
    assert!(!relayed_from_a_person(Some("hub-auto-prompt-3")));
    assert!(!relayed_from_a_person(Some("lane-ledger-drive-2")));
    assert!(!relayed_from_a_person(None));
}

#[tokio::test]
async fn five_keystroke_notes_in_one_window_record_one_turn_without_text() {
    let pool = lane_pool().await;
    let bursts = KeystrokeBursts::default();
    let start = 1_000_000;
    let mut recorded = 0;
    for offset in 0..5 {
        if record_human_keystrokes(&pool, &bursts, "pane-1", start + offset * 100)
            .await
            .unwrap()
        {
            recorded += 1;
        }
    }
    assert_eq!(recorded, 1);
    assert_eq!(
        turn_rows(&pool).await,
        vec![("human_correction".to_owned(), None)]
    );
    let window = crate::agent_control::policy::HUMAN_TYPING_WINDOW_MS;
    assert!(
        record_human_keystrokes(&pool, &bursts, "pane-1", start + window)
            .await
            .unwrap()
    );
    assert_eq!(turn_rows(&pool).await.len(), 2);
}

#[tokio::test]
async fn keystrokes_in_a_pane_without_a_lane_record_nothing() {
    let pool = lane_pool().await;
    let bursts = KeystrokeBursts::default();
    assert!(!record_human_keystrokes(&pool, &bursts, "pane-9", 1_000)
        .await
        .unwrap());
    assert!(turn_rows(&pool).await.is_empty());
}

#[tokio::test]
async fn a_relayed_send_records_a_human_correction_with_a_short_excerpt() {
    let pool = lane_pool().await;
    let op = AgentControlOp::Send {
        session_id: "pane-1".into(),
        text: format!("please also fix the docs {}", "and more ".repeat(80)),
        request_id: Some("lane-ledger-owner-msg7".into()),
    };
    assert!(record_control_turn(&pool, &op).await.unwrap());
    let rows = turn_rows(&pool).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "human_correction");
    let excerpt = rows[0].1.clone().unwrap();
    assert!(excerpt.starts_with("please also fix the docs"));
    assert!(excerpt.chars().count() <= 240);
}

/// The holder applies a standby's forwarded keystroke note to its own hub DB, attributed to
/// the sender machine; an unknown kind writes nothing.
#[tokio::test]
async fn a_forwarded_keystroke_note_lands_in_the_holders_hub_db_with_the_sender_host() {
    let pool = lane_pool().await;
    ferryx_hub::lanes::state::set_host(&pool, "ledger", "mach-a")
        .await
        .unwrap();
    let applied = apply_observation_to(
        &pool,
        "mach-a",
        json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 9_000_000_u64}),
    )
    .await
    .unwrap();
    assert_eq!(
        applied,
        json!({"ok": true, "recorded": true, "hostId": "mach-a"})
    );
    assert_eq!(
        turn_rows(&pool).await,
        vec![("human_correction".to_owned(), None)]
    );
    let refused = apply_observation_to(&pool, "mach-a", json!({"kind": "other"}))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "INVALID_REQUEST");
    assert_eq!(turn_rows(&pool).await.len(), 1);
}

/// A standby offers a line again when the answer to it was lost: the owner reads it once.
#[tokio::test]
async fn a_forwarded_owner_notice_is_kept_once() {
    let pool = lane_pool().await;
    let notice = json!({"kind": "ownerNotice", "key": "fence:omo:1000", "text": "omo is fenced"});
    for _ in 0..2 {
        let answer = apply_observation_to(&pool, "mach-a", notice.clone())
            .await
            .unwrap();
        assert_eq!(answer, json!({"ok": true, "hostId": "mach-a"}));
    }
    let waiting = ferryx_hub::spend_guard::waiting_notices(&pool)
        .await
        .unwrap();
    let line = ("fence:omo:1000".to_owned(), "omo is fenced".to_owned());
    assert_eq!(waiting, [line]);
    assert!(ferryx_hub::spend_guard::harness_fenced(&pool)
        .await
        .unwrap());
}

#[tokio::test]
async fn a_supervisor_goal_send_records_a_supervisor_proposal() {
    let pool = lane_pool().await;
    let op = AgentControlOp::Send {
        session_id: "pane-1".into(),
        text: "run the tests".into(),
        request_id: Some("hub-goal-ledger-1".into()),
    };
    assert!(record_control_turn(&pool, &op).await.unwrap());
    let auto = AgentControlOp::Send {
        session_id: "pane-1".into(),
        text: "1".into(),
        request_id: Some("hub-auto-prompt-3".into()),
    };
    assert!(!record_control_turn(&pool, &auto).await.unwrap());
    assert_eq!(
        turn_rows(&pool).await,
        vec![(
            "supervisor_proposal".to_owned(),
            Some("run the tests".to_owned())
        )]
    );
}

/// One idle reading ends exactly one supervisor run, which the supervisor's completion path
/// grades once: there is no second, legacy grading of the same turn. The pane's legacy turn
/// (if one still runs there) is only cleared, and only after a working reading; an idle
/// reading that repeats clears nothing more.
#[test]
fn one_idle_reading_settles_one_run_and_grades_nothing_else() {
    use crate::agent_control::events::AgentObservation;
    use crate::agent_control::{AgentStateSource, AgentTier};
    let reading = |state: AgentControlState, sequence: u64| AgentObservation {
        sequence,
        session_id: "pane-1".into(),
        state,
        state_source: AgentStateSource::Provider,
        tier: AgentTier::Native,
        prompt_id: None,
        kind: None,
        screen_revision: None,
        state_since_ms: None,
        screen_changed_at_ms: None,
        read: false,
        completed_at_ms: None,
        last_seen_at_ms: None,
        lease_expires_at_ms: None,
    };
    let mut worked = std::collections::HashSet::new();
    let none = Settles {
        pty_run: false,
        legacy_turn: false,
    };
    assert_eq!(
        settles_of(&mut worked, &reading(AgentControlState::Working, 1)),
        none
    );
    assert_eq!(
        settles_of(&mut worked, &reading(AgentControlState::Idle, 2)),
        Settles {
            pty_run: true,
            legacy_turn: true
        }
    );
    // The same idle state read again: the run's settle is an idempotent no-op in the store,
    // and no legacy turn is cleared twice.
    assert_eq!(
        settles_of(&mut worked, &reading(AgentControlState::Idle, 3)),
        Settles {
            pty_run: true,
            legacy_turn: false
        }
    );
    // An idle reading with a pending prompt is a question, not the end of a turn.
    let mut asking = reading(AgentControlState::Working, 4);
    settles_of(&mut worked, &asking);
    asking.state = AgentControlState::Idle;
    asking.prompt_id = Some("p1".into());
    assert_eq!(settles_of(&mut worked, &asking), none);
}

/// A legacy turn that ended while no generation listened (its pane is already idle at start)
/// is settled by the generation's startup sweep, so the conversion that waits for it ends at
/// once instead of at its 10-minute drain; a pane already working is remembered, so its idle
/// reading in the loop ends its turn too. After the conversion nothing is cleared any more.
#[tokio::test]
async fn the_startup_sweep_settles_a_legacy_turn_that_ended_before_the_generation() {
    use crate::agent_control::events::AgentObservation;
    use crate::agent_control::{AgentStateSource, AgentTier};
    use ferryx_hub::goals::contract::{contract_of, set_contract, set_proposal, RequirementSpec};
    use ferryx_hub::goals::{GoalMode, ProposalState};
    let reading = |session: &str, state: AgentControlState| AgentObservation {
        sequence: 1,
        session_id: session.into(),
        state,
        state_source: AgentStateSource::Provider,
        tier: AgentTier::Native,
        prompt_id: None,
        kind: None,
        screen_revision: None,
        state_since_ms: None,
        screen_changed_at_ms: None,
        read: false,
        completed_at_ms: None,
        last_seen_at_ms: None,
        lease_expires_at_ms: None,
    };
    let pool = ferryx_hub::storage::memory().await.unwrap();
    for (lane, pane) in [("ledger", "pane-done"), ("nightly", "pane-busy")] {
        ferryx_hub::lanes::state::insert_lane(
            &pool,
            lane,
            "Legacy",
            "lead",
            "/repo",
            "file marker",
        )
        .await
        .unwrap();
        let requirement = RequirementSpec {
            id: "r1".into(),
            text: "runs".into(),
            verifier: "true".into(),
        };
        set_contract(&pool, lane, &[requirement], GoalMode::Full, 5)
            .await
            .unwrap();
        ferryx_hub::lanes::state::set_pane(&pool, lane, pane)
            .await
            .unwrap();
        set_proposal(&pool, lane, "run the tests", &[], ProposalState::Sent, None)
            .await
            .unwrap();
    }
    let (done, converted) = tokio::sync::watch::channel(false);
    let mut worked = std::collections::HashSet::new();
    let mut runs = Vec::new();
    sweep_latest(
        &pool,
        &mut worked,
        &converted,
        [
            reading("pane-done", AgentControlState::Idle),
            reading("pane-busy", AgentControlState::Working),
        ],
        |latest| runs.push(latest.session_id.clone()),
    )
    .await;
    assert_eq!(runs, ["pane-done"], "the idle pane's run settles");
    assert!(
        worked.contains("pane-busy"),
        "the working pane is remembered"
    );
    assert!(
        contract_of(&pool, "ledger")
            .await
            .unwrap()
            .unwrap()
            .proposal
            .is_none(),
        "the ended turn is cleared"
    );

    // The working pane's idle reading in the loop ends its turn; the conversion that waited
    // for it then finishes long before its drain, with nothing expired.
    let conversion = tokio::spawn({
        let pool = pool.clone();
        async move {
            ferryx_hub::supervisor::cutover::convert_at_startup(&pool, LEGACY_TURN_DRAIN).await
        }
    });
    let idle = reading("pane-busy", AgentControlState::Idle);
    assert_eq!(
        settles_of(&mut worked, &idle),
        Settles {
            pty_run: true,
            legacy_turn: true
        }
    );
    assert!(
        ferryx_hub::supervisor::cutover::settle_legacy_turn(&pool, "pane-busy")
            .await
            .unwrap()
    );
    let finished = tokio::time::timeout(std::time::Duration::from_secs(10), conversion)
        .await
        .expect("the conversion ends with the settle, not the drain")
        .unwrap()
        .unwrap();
    assert!(finished.expired.is_empty(), "{finished:?}");

    // After the conversion the sweep clears nothing.
    done.send_replace(true);
    set_proposal(&pool, "ledger", "left over", &[], ProposalState::Sent, None)
        .await
        .unwrap();
    sweep_latest(
        &pool,
        &mut worked,
        &converted,
        [reading("pane-done", AgentControlState::Idle)],
        |_| {},
    )
    .await;
    assert!(
        contract_of(&pool, "ledger")
            .await
            .unwrap()
            .unwrap()
            .proposal
            .is_some(),
        "no write after the conversion"
    );
}
