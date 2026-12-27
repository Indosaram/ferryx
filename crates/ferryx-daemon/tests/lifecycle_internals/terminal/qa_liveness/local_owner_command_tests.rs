use super::valid_local_owner_command_id;

#[test]
fn command_id_rejects_path_components_and_unbounded_values() {
    assert!(valid_local_owner_command_id("cmd-01_A"));
    assert!(!valid_local_owner_command_id("../cmd"));
    assert!(!valid_local_owner_command_id(""));
    assert!(!valid_local_owner_command_id(&"a".repeat(97)));
}
