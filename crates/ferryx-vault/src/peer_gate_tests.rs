use super::*;

#[test]
fn what_each_standing_is_refused_and_how_far_it_is_trusted() {
    assert!(refuses(PeerStanding::Barred));
    assert!(refuses(PeerStanding::Foreign));
    assert!(!refuses(PeerStanding::Detached));
    assert!(!refuses(PeerStanding::Open));
    // A process the daemon cannot tie to a pane is unproven: an allow asks the owner.
    assert_eq!(trust(PeerStanding::Detached), CallerTrust::Unverified);
    assert_eq!(trust(PeerStanding::Open), CallerTrust::Verified);
}
