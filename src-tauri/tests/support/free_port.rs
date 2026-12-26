//! Ports for the processes a test starts.

use std::net::{Ipv4Addr, TcpListener};
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};

/// Below the ports every OS gives to a port-0 bind or an outgoing connection (Linux from 32768,
/// macOS and Windows from 49152), so nothing takes one before the started process binds it.
const PORTS: Range<u16> = 20_000..32_000;

/// A port no other call in this process returned, free on every address when it was looked at.
pub fn free_port() -> u16 {
    static TAKEN: AtomicU32 = AtomicU32::new(0);
    let count = u32::from(PORTS.end - PORTS.start);
    // Test processes that run at once start at different places.
    let first = std::process::id().wrapping_mul(97) % count;
    for _ in 0..count {
        let offset = (first + TAKEN.fetch_add(1, Ordering::Relaxed)) % count;
        let port = PORTS.start + u16::try_from(offset).unwrap();
        let free = |address: Ipv4Addr| TcpListener::bind((address, port)).is_ok();
        if free(Ipv4Addr::LOCALHOST) && free(Ipv4Addr::UNSPECIFIED) {
            return port;
        }
    }
    panic!("no free port in {PORTS:?}");
}
