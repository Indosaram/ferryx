use super::*;

#[test]
fn what_each_standing_is_refused() {
    for method in [
        "hello",
        "status",
        "agent.register",
        "list_items",
        "request_lease",
    ] {
        assert!(refuses(PeerStanding::Barred, method, true), "{method}");
        assert!(refuses(PeerStanding::Foreign, method, true), "{method}");
        assert!(!refuses(PeerStanding::Open, method, false), "{method}");
    }
    for method in SILENT_METHODS {
        assert!(refuses(PeerStanding::Detached, method, false), "{method}");
        assert!(!refuses(PeerStanding::Detached, method, true), "{method}");
    }
    // Registering and asking for a missing item both wait for the owner.
    for method in ["hello", "status", "agent.register", "need"] {
        assert!(!refuses(PeerStanding::Detached, method, false), "{method}");
    }
}
