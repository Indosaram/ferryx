use super::*;

#[test]
fn wire_rules_round_trip_through_the_guard_snapshot_shape() {
    for action in [
        AgentGuardAction::Allow,
        AgentGuardAction::Ask,
        AgentGuardAction::Deny,
    ] {
        let wire = AgentGuardRule {
            id: "r".into(),
            pattern: "rm *".into(),
            action,
            provider: None,
        };
        assert_eq!(wire_rule(&guard_rule(wire.clone()).unwrap()), wire);
    }
    let scoped = AgentGuardRule {
        id: "r".into(),
        pattern: "*".into(),
        action: AgentGuardAction::Deny,
        provider: Some("claude".into()),
    };
    assert_eq!(
        guard_rule(scoped).unwrap_err().code,
        IpcErrorCode::InvalidArgument
    );
    assert!(account_provider("claude").is_ok());
    assert_eq!(
        account_provider("nope").unwrap_err().code,
        IpcErrorCode::InvalidArgument
    );
}
