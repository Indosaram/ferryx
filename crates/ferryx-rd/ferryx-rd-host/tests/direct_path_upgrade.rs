//! A session that reaches its host through a loopback tunnel (as an SSH `rd-bridge` or a relay
//! pump does) moves its media to a direct UDP path on its own, and media stops crossing the
//! tunnel, whether or not both builds measure by echo.
#![cfg(feature = "testing")]

mod support;

use std::time::Duration;

use ferryx_rd_app::SessionConfig;
use ferryx_rd_proto::Capabilities;
use support::{Setup, BOUND};

fn moves_to_a_direct_path(setup: Setup) {
    if support::lan().is_none() {
        return;
    }
    support::without_stun();
    let rig = support::rig(setup, |_| {});
    let (direct_events, _) = rig.stay_direct();
    assert!(direct_events > 30, "media flowed on the direct path");
    rig.shutdown();
}

#[test]
fn tunneled_session_moves_media_to_a_direct_udp_path() {
    moves_to_a_direct_path(Setup::default());
}

#[test]
fn a_host_without_the_echo_still_gets_the_client_a_direct_path() {
    moves_to_a_direct_path(Setup {
        withheld_by_host: Capabilities::DIRECT_PATH_ECHO,
        ..Setup::default()
    });
}

#[test]
fn a_client_without_the_echo_still_gets_a_direct_path() {
    moves_to_a_direct_path(Setup {
        client_capabilities: support::without(
            SessionConfig::implemented_capabilities(),
            Capabilities::DIRECT_PATH_ECHO,
        ),
        ..Setup::default()
    });
}

/// The peer lacks both UDP lanes, so only the echo itself keeps the host reading its datagrams
/// after the switch; a still screen leaves the echoes as the only proof the path works.
#[test]
fn a_still_screen_keeps_the_direct_path_without_the_udp_lanes() {
    if support::lan().is_none() {
        return;
    }
    support::without_stun();
    let setup = Setup {
        client_capabilities: support::without(
            SessionConfig::implemented_capabilities(),
            Capabilities::FEC_NACK | Capabilities::UDP_INPUT,
        ),
        frame_interval: Duration::from_secs(3600),
        ..Setup::default()
    };
    let rig = support::rig(setup, |_| {});
    rig.receive_until(BOUND, "direct path", |rig| rig.session.direct_path_active());
    // Staying direct over time without media is what is under test.
    rig.hold(Duration::from_secs(30), true);
    rig.shutdown();
}
