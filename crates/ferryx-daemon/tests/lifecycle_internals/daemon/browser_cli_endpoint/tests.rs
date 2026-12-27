use super::*;

#[test]
fn claim_browser_cli_endpoint_is_exclusive_until_guard_drops() {
    let dir = tempfile::tempdir().expect("tempdir");
    let endpoint = dir.path().join("browser.sock");

    let first = claim_browser_cli_endpoint(&endpoint)
        .expect("first claim succeeds")
        .expect("first claim acquires lock");
    let second = claim_browser_cli_endpoint(&endpoint).expect("second claim checks cleanly");
    assert!(second.is_none(), "live guard must block a concurrent claim");

    drop(first);

    let reclaimed = claim_browser_cli_endpoint(&endpoint)
        .expect("reclaim succeeds")
        .expect("reclaim acquires lock after drop");
    drop(reclaimed);
}
