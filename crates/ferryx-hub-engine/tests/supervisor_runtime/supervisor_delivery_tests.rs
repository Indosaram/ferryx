    use ferryx_hub_engine::supervisor::delivery::*;
    use std::sync::Arc;

    #[test]
    fn the_one_shot_fence_refuses_only_before_the_first_byte() {
        let revocations = Arc::new(Revocations::default());
        revocations.revoke(["fence-early"]);
        let early = Arc::clone(&revocations).one_shot_fence("fence-early");
        assert_eq!(early(), Err(SEND_REVOKED));
        assert_eq!(
            early(),
            Err(SEND_REVOKED),
            "still refused: nothing was typed"
        );
        revocations.forget("fence-early");

        let late = Arc::clone(&revocations).one_shot_fence("fence-late");
        assert_eq!(late(), Ok(()), "the first byte is allowed");
        revocations.revoke(["fence-late"]);
        assert_eq!(late(), Ok(()), "once typed, Enter is never withheld");
        assert_eq!(
            revocations.check_before_typing("fence-late"),
            Err(SEND_REVOKED)
        );
        revocations.forget("fence-late");
        assert_eq!(revocations.check_before_typing("fence-late"), Ok(()));
    }

    #[test]
    fn another_fence_never_sees_these_revocations() {
        let first = Revocations::default();
        first.revoke(["sv-goal-r1-d1"]);
        assert_eq!(
            first.check_before_typing("sv-goal-r1-d1"),
            Err(SEND_REVOKED)
        );
        assert_eq!(
            Revocations::default().check_before_typing("sv-goal-r1-d1"),
            Ok(())
        );
    }
