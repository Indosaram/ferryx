use ferryx_hub_engine::supervisor::ownership::*;

#[test]
fn unsafe_text_is_refused() {
    assert!(safe_to_send("Please report progress."));
    assert!(!safe_to_send("run `rm -rf`"));
    assert!(!safe_to_send("echo $(whoami)"));
}
