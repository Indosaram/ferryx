use super::*;

#[test]
fn install_skips_absent_directory() {
    let dir = std::env::temp_dir().join(format!("ferryx-ext-absent-{}", std::process::id()));
    assert!(!install_into(&dir, BASE_AGENT_ID).expect("absent dir is not an error"));
}

#[test]
fn install_writes_then_becomes_idempotent() {
    let dir = std::env::temp_dir().join(format!("ferryx-ext-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create dir");

    assert!(install_into(&dir, BASE_AGENT_ID).expect("first install writes"));
    let written = std::fs::read_to_string(dir.join(EXTENSION_FILE_NAME)).expect("read back");
    assert_eq!(written, extension_source_for(BASE_AGENT_ID).unwrap());

    assert!(
        !install_into(&dir, BASE_AGENT_ID).expect("second install is a no-op"),
        "an unchanged extension must not be rewritten"
    );

    std::fs::write(dir.join(EXTENSION_FILE_NAME), "stale contents").expect("stale");
    assert!(install_into(&dir, BASE_AGENT_ID).expect("stale install rewrites"));
    assert_eq!(
        std::fs::read_to_string(dir.join(EXTENSION_FILE_NAME)).expect("read back"),
        extension_source_for(BASE_AGENT_ID).unwrap()
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn install_writes_each_agents_own_payload() {
    let root = std::env::temp_dir().join(format!("ferryx-ext-agents-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    for (dir, agent) in EXTENSION_AGENTS {
        let target_dir = root.join(dir).join("agent").join("extensions");
        std::fs::create_dir_all(&target_dir).unwrap();
        assert!(install_into(&target_dir, agent).unwrap());
        let written = std::fs::read_to_string(target_dir.join(EXTENSION_FILE_NAME)).unwrap();
        assert_eq!(
            written,
            extension_source_for(agent).unwrap(),
            "the {agent} install must write that agent's own payload"
        );
        assert!(
            !install_into(&target_dir, agent).unwrap(),
            "an unchanged {agent} install must not be rewritten"
        );
    }
    std::fs::remove_dir_all(&root).ok();
}
