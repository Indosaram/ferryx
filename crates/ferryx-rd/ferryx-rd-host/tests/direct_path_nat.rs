//! A host that is reachable only at the public address a STUN server reports for its media
//! socket, through a translator that rewrites ports as a NAT does, still gets the tunneled
//! session's media moved to a direct path: both sides learn their public addresses over STUN,
//! offer only those, and the client chooses the address that reaches the host through the
//! translator.
//!
//! The same translator stands between the two for the direct path's timing: slow from the start,
//! turning slow, and going silent.
//!
//! What this does not emulate: a NAT's inbound filtering (which the host's punches open in the
//! field) and a symmetric NAT (which maps each destination to a new port, so a STUN-learned
//! address does not reach it; such a session stays on its tunnel).
#![cfg(feature = "testing")]

mod support;

use std::net::Ipv4Addr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use support::{Link, Rig, BOUND};

/// A rig behind a translator with a fast link, once media has settled on the direct path.
fn settled_behind_nat(lan: Ipv4Addr) -> (Rig, Arc<Link>) {
    let link = Arc::new(Link::default());
    let rig = support::rig_behind_nat(lan, &link);
    rig.stay_direct();
    (rig, link)
}

#[test]
fn host_reachable_only_at_its_stun_address_gets_a_direct_path() {
    let Some(lan) = support::lan() else {
        return;
    };
    let (rig, link) = settled_behind_nat(lan);
    assert!(
        support::stun(lan).asked.load(Ordering::SeqCst) >= 2,
        "host and client both asked STUN"
    );
    let via_nat = link.host_datagrams();
    assert!(
        via_nat > 30,
        "media reached the client through the host's public address ({via_nat} datagrams)"
    );
    rig.shutdown();
}

#[test]
fn a_two_second_direct_path_is_never_chosen() {
    let Some(lan) = support::lan() else {
        return;
    };
    let link = Arc::new(Link::default());
    link.set_one_way_delay(Duration::from_secs(1));
    let rig = support::rig_behind_nat(lan, &link);
    rig.receive_until(BOUND, "measurement of the slow path", |_| {
        link.client_datagrams() >= 10
    });
    // The choice falls due within this window, and every reply that will come has come.
    rig.hold(Duration::from_secs(5), false);
    rig.await_tunnel_frame();
    rig.shutdown();
}

#[test]
fn a_direct_path_that_becomes_slow_returns_to_the_tunnel() {
    let Some(lan) = support::lan() else {
        return;
    };
    let (rig, link) = settled_behind_nat(lan);
    link.set_one_way_delay(Duration::from_millis(200));
    // Slow replies must outweigh the fast ones and then stay the median for ten seconds.
    rig.receive_until(
        Duration::from_secs(45),
        "return from the slow path",
        |rig| !rig.session.direct_path_active(),
    );
    rig.await_tunnel_frame();
    rig.shutdown();
}

#[test]
fn a_direct_path_that_goes_silent_returns_to_the_tunnel_within_five_seconds() {
    let Some(lan) = support::lan() else {
        return;
    };
    let (rig, link) = settled_behind_nat(lan);
    link.cut();
    rig.receive_until(
        Duration::from_secs(5),
        "return from the silent path",
        |rig| !rig.session.direct_path_active(),
    );
    rig.await_tunnel_frame();
    rig.shutdown();
}
