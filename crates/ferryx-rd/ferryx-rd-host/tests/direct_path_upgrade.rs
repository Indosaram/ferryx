//! A session that reaches its host through a loopback tunnel (as an SSH `rd-bridge` or a relay
//! pump does) moves its media to a direct UDP path on its own, and media stops crossing the
//! tunnel.
#![cfg(feature = "testing")]

mod support;

#[test]
fn tunneled_session_moves_media_to_a_direct_udp_path() {
    if ferryx_rd_host::session::self_deliverable_ipv4_candidates().is_empty() {
        eprintln!(
            "skipped: no interface address delivers this process its own datagrams (host firewall)"
        );
        return;
    }
    // Interface addresses only: this binary's process never contacts a public STUN server.
    std::env::set_var(ferryx_rd_net::direct_path::STUN_SERVERS_ENV, "");
    let rig = support::rig(|_| {});
    let (direct_events, _) = rig.stay_direct();
    assert!(direct_events > 30, "media flowed on the direct path");
    rig.shutdown();
}
