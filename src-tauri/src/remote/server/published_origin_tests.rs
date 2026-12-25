use super::{published_origins_for, DirectGatewayGateStatus};
use crate::paired_host::inventory::PublishedOriginKind;
use std::net::SocketAddr;

fn addr(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

#[test]
fn only_a_dialable_listener_is_offered_to_a_paired_client() {
    // The loopback listener is the primary one and is always private: a client on another
    // machine cannot reach it, so advertising it would only add a guaranteed failure.
    assert!(published_origins_for(&DirectGatewayGateStatus::LoopbackOnly).is_empty());

    // A gated LAN listener refused to serve, so it must not be offered either.
    assert!(
        published_origins_for(&DirectGatewayGateStatus::InsecureLanGated {
            address: addr("192.168.1.9:43821"),
            reason: "insecure direct is disabled".into(),
        })
        .is_empty()
    );

    // The zero-address and loopback spellings never leak, whatever the gate claimed.
    for leak in ["127.0.0.1:43821", "[::1]:43821"] {
        assert!(
            published_origins_for(&DirectGatewayGateStatus::InsecureLanAllowed {
                address: addr(leak),
            })
            .is_empty()
        );
    }

    let overlay = published_origins_for(&DirectGatewayGateStatus::OverlaySecure {
        address: addr("100.101.102.103:43821"),
    });
    assert_eq!(overlay.len(), 1);
    assert_eq!(overlay[0].kind, PublishedOriginKind::Tailscale);
    assert_eq!(overlay[0].origin, "http://100.101.102.103:43821");
    assert!(
        overlay[0].observed_at > 1_600_000_000_000,
        "observation time is epoch milliseconds, not seconds"
    );

    let lan = published_origins_for(&DirectGatewayGateStatus::InsecureLanAllowed {
        address: addr("192.168.1.9:43821"),
    });
    assert_eq!(lan.len(), 1);
    assert_eq!(lan[0].kind, PublishedOriginKind::Lan);
    assert_eq!(lan[0].origin, "http://192.168.1.9:43821");
}
