use super::*;

#[test]
fn guard_settings_default_to_enforce_and_survive_a_reread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent-guard-rules.json");
    assert_eq!(
        read_guard_settings(&path),
        AgentGuardSettings {
            mode: AgentGuardMode::Enforce,
            opaque_shell: AgentGuardAction::Ask,
        }
    );
    let chosen = AgentGuardSettings {
        mode: AgentGuardMode::Warn,
        opaque_shell: AgentGuardAction::Allow,
    };
    assert_eq!(write_guard_settings(&path, chosen).unwrap(), chosen);
    assert_eq!(read_guard_settings(&path), chosen);

    std::fs::write(&path, b"{").unwrap();
    assert!(write_guard_settings(&path, chosen).is_err());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"{",
        "a damaged file is kept"
    );
}

#[test]
fn wire_rules_round_trip_through_the_guard_snapshot_shape() {
    for action in [
        AgentGuardAction::Allow,
        AgentGuardAction::Warn,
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
