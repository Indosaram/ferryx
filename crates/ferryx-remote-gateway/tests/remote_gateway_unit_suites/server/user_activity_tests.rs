use super::is_user_activity;
use axum::http::Method;

#[test]
fn supervisor_traffic_a_machine_sends_by_itself_is_not_user_activity() {
    for path in [
        "/api/v1/supervisor/fence",
        "/api/v1/supervisor/observe",
        "/api/v1/supervisor/peer/read",
        "/api/v1/supervisor/peer/memory-sync",
    ] {
        assert!(!is_user_activity(&Method::POST, path), "{path}");
    }
    // The user's own supervisor requests still keep the host awake.
    for path in [
        "/api/v1/supervisor/request",
        "/api/v1/supervisor/peer/converse",
        "/api/v1/supervisor/peer/chat",
    ] {
        assert!(is_user_activity(&Method::POST, path), "{path}");
    }
    assert!(!is_user_activity(&Method::GET, "/api/v1/supervisor"));
}
