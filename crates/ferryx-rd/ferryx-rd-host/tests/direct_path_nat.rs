//! A host that is reachable only at the public address a STUN server reports for its media
//! socket, through a translator that rewrites ports as a NAT does, still gets the tunneled
//! session's media moved to a direct path: both sides learn their public addresses over STUN,
//! offer only those, and the probe that reaches the host through the translator wins.
//!
//! What this does not emulate: a NAT's inbound filtering (which the host's punches open in the
//! field) and a symmetric NAT (which maps each destination to a new port, so a STUN-learned
//! address does not reach it; such a session stays on its tunnel).
#![cfg(feature = "testing")]

mod support;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// A binding response mapping the request to `mapped`.
fn binding_response(request: &[u8], mapped: SocketAddr) -> Vec<u8> {
    let SocketAddr::V4(mapped) = mapped else {
        unreachable!("IPv4 only")
    };
    let cookie = 0x2112_a442_u32;
    let mut response = vec![0x01, 0x01, 0, 12];
    response.extend_from_slice(&cookie.to_be_bytes());
    response.extend_from_slice(&request[8..20]);
    response.extend_from_slice(&[0x00, 0x20, 0, 8, 0, 1]);
    response.extend_from_slice(&(mapped.port() ^ (cookie >> 16) as u16).to_be_bytes());
    response.extend_from_slice(&(u32::from(*mapped.ip()) ^ cookie).to_be_bytes());
    response
}

/// The host's NAT: datagrams to `outer` from each outside peer reach the host from that peer's
/// own inside port, and the host's replies to that port leave from `outer`.
fn host_nat(lan: IpAddr, host: SocketAddr, to_client: Arc<AtomicU64>) -> SocketAddr {
    let outer = UdpSocket::bind((lan, 0)).unwrap();
    let public = outer.local_addr().unwrap();
    thread::spawn(move || {
        let mut inside: HashMap<SocketAddr, UdpSocket> = HashMap::new();
        let mut buffer = [0_u8; 65536];
        while let Ok((length, peer)) = outer.recv_from(&mut buffer) {
            let socket = inside.entry(peer).or_insert_with(|| {
                let socket = UdpSocket::bind((lan, 0)).unwrap();
                let (reply, outer) = (socket.try_clone().unwrap(), outer.try_clone().unwrap());
                let to_client = Arc::clone(&to_client);
                thread::spawn(move || {
                    let mut buffer = [0_u8; 65536];
                    while let Ok((length, _)) = reply.recv_from(&mut buffer) {
                        to_client.fetch_add(1, Ordering::SeqCst);
                        let _ = outer.send_to(&buffer[..length], peer);
                    }
                });
                socket
            });
            let _ = socket.send_to(&buffer[..length], host);
        }
    });
    public
}

#[test]
fn host_reachable_only_at_its_stun_address_gets_a_direct_path() {
    let Some(lan) = ferryx_rd_host::session::self_deliverable_ipv4_candidates()
        .into_iter()
        .next()
        .map(IpAddr::V4)
    else {
        eprintln!(
            "skipped: no interface address delivers this process its own datagrams (host firewall)"
        );
        return;
    };
    let stun = UdpSocket::bind("127.0.0.1:0").unwrap();
    std::env::set_var(
        ferryx_rd_net::direct_path::STUN_SERVERS_ENV,
        stun.local_addr().unwrap().to_string(),
    );
    std::env::set_var(ferryx_rd_net::direct_path::CANDIDATES_ENV, "reflexive");
    let through_nat = Arc::new(AtomicU64::new(0));
    let host_public = Arc::new(Mutex::new(None::<(u16, SocketAddr)>));
    let stun_asked = Arc::new(AtomicU64::new(0));
    {
        let (host_public, stun_asked) = (Arc::clone(&host_public), Arc::clone(&stun_asked));
        thread::spawn(move || {
            let mut buffer = [0_u8; 512];
            while let Ok((length, from)) = stun.recv_from(&mut buffer) {
                if length < 20 {
                    continue;
                }
                stun_asked.fetch_add(1, Ordering::SeqCst);
                // The host's socket maps to its NAT's outer address; the client's socket listens
                // on every interface, so its own LAN address is a faithful public one.
                let mapped = match *host_public.lock().unwrap() {
                    Some((port, public)) if port == from.port() => public,
                    _ => SocketAddr::new(lan, from.port()),
                };
                let _ = stun.send_to(&binding_response(&buffer[..length], mapped), from);
            }
        });
    }
    let rig = support::rig(|host_port| {
        let public = host_nat(
            lan,
            SocketAddr::new(lan, host_port),
            Arc::clone(&through_nat),
        );
        *host_public.lock().unwrap() = Some((host_port, public));
    });
    let (direct_events, _) = rig.stay_direct();
    assert!(direct_events > 30, "media flowed on the direct path");
    assert!(
        stun_asked.load(Ordering::SeqCst) >= 2,
        "host and client both asked STUN"
    );
    let via_nat = through_nat.load(Ordering::SeqCst);
    assert!(
        via_nat > 30,
        "media reached the client through the host's public address ({via_nat} datagrams)"
    );
    rig.shutdown();
}
