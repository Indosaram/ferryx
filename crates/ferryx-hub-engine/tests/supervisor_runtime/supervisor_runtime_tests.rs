    use std::time::Duration;

    use ferryx_hub_engine::supervisor::runtime::*;
    use ferryx_hub_engine::supervisor::app_work::{live_turn_channel, AppTurnGuard};
    use ferryx_hub_engine::supervisor::changes::Change;
    use ferryx_hub_engine::supervisor::role_health::{RoleHealth, Transition};

    const BOUND: Duration = Duration::from_secs(5);

    fn failing(role: &str) -> RoleHealth {
        RoleHealth {
            role: role.to_owned(),
            state: "failing",
            code: None,
            consecutive_failures: 3,
            last_error: None,
            failing_since: None,
            last_ok_at: None,
            last_call_at: None,
        }
    }

    /// Generation 1 records a revocation, a live turn, a role observation and a change, then a
    /// stand-down ends it and generation 2 starts in the same process: generation 2 sees none
    /// of it, and what generation 1 left behind (its turn token, its turn guard) cannot act on
    /// generation 2.
    #[tokio::test]
    async fn a_later_generation_starts_with_none_of_an_earlier_ones_state() {
        let first = SupervisorRuntime::new();
        first.revocations().revoke(["sv-goal-g1-r1-d1"]);
        let old_turn = AppTurnGuard::begin(first.turns(), "g1-message", "first generation");
        let old_token = old_turn.token();
        assert!(live_turn_channel(first.turns(), Some(old_token)).is_some());
        assert_eq!(
            first.roles().note(&failing("decision")),
            Some(Transition::EnteredFailure)
        );
        let mut first_changes = first.changes().subscribe();
        first.changes().announce("goal-g1");

        let second = SupervisorRuntime::new();
        assert_ne!(second.id(), first.id());
        assert!(
            second
                .revocations()
                .check_before_typing("sv-goal-g1-r1-d1")
                .is_ok(),
            "generation 1's revocation does not refuse a generation 2 send"
        );
        assert!(
            live_turn_channel(second.turns(), Some(old_token)).is_none(),
            "generation 1's turn token names no turn of generation 2"
        );
        let new_turn = AppTurnGuard::begin(second.turns(), "g2-message", "second generation");
        assert_eq!(
            new_turn.token() & 0xffff_ffff,
            old_token & 0xffff_ffff,
            "both turns have sequence 1"
        );
        assert!(
            live_turn_channel(second.turns(), Some(old_token)).is_none(),
            "the old token is refused even while a turn with its sequence is live"
        );
        drop(old_turn);
        assert!(
            live_turn_channel(second.turns(), Some(new_turn.token())).is_some(),
            "the old guard's drop removed nothing from generation 2"
        );
        assert!(
            live_turn_channel(first.turns(), Some(old_token)).is_none(),
            "it removed its own turn"
        );
        assert_eq!(
            second.roles().note(&failing("decision")),
            Some(Transition::EnteredFailure),
            "generation 2 has not seen generation 1's observation of the role"
        );

        let mut second_changes = second.changes().subscribe();
        first.changes().announce("goal-g1-late");
        second.changes().announce("goal-g2");
        let heard = tokio::time::timeout(BOUND, second_changes.recv())
            .await
            .expect("generation 2's change arrives")
            .expect("the channel is open");
        assert_eq!(heard, Change::Goal("goal-g2".into()));
        assert!(
            second_changes.try_recv().is_err(),
            "nothing of generation 1 reached it"
        );
        let mut first_heard = Vec::new();
        while let Ok(change) = first_changes.try_recv() {
            first_heard.push(change);
        }
        assert_eq!(
            first_heard,
            [
                Change::Goal("goal-g1".into()),
                Change::Goal("goal-g1-late".into()),
            ],
            "and generation 1 heard none of generation 2"
        );
    }

    #[tokio::test]
    async fn generation_cancel_notifies_receivers_and_persists_without_waiters() {
        let runtime = SupervisorRuntime::new();
        assert!(!runtime.is_generation_cancelled());
        let mut rx = runtime.generation_cancel_rx();
        assert!(!*rx.borrow());

        runtime.cancel_generation();
        assert!(runtime.is_generation_cancelled());
        rx.changed().await.expect("cancel signal arrives");
        assert!(*rx.borrow());

        let late = SupervisorRuntime::new();
        late.cancel_generation();
        assert!(late.is_generation_cancelled());
        assert!(*late.generation_cancel_rx().borrow());
    }
