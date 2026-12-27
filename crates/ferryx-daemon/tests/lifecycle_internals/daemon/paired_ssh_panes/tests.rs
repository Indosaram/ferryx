use super::*;

#[test]
fn records_survive_a_reload_and_leave_only_when_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paired_ssh_panes.json");
    assert!(load(&path).unwrap().is_empty());
    insert(&path, "daemon-session:a", "ssh:one").unwrap();
    insert(&path, "daemon-session:b", "ssh:two").unwrap();
    remove(&path, "daemon-session:a").unwrap();
    let panes = load(&path).unwrap();
    assert_eq!(panes.len(), 1);
    assert_eq!(panes["daemon-session:b"], "ssh:two");
}

#[test]
fn a_malformed_file_is_an_error_and_is_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paired_ssh_panes.json");
    std::fs::write(&path, b"{not json").unwrap();
    assert!(load(&path).is_err());
    assert!(insert(&path, "daemon-session:a", "ssh:one").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
}
