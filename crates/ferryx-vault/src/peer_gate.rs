//! Who is on the other end of an agent-surface connection, and what it may ask.
//!
//! The broker treats a connection without a capability as `anonymous`, which a wildcard rule may
//! allow, and it cannot see which process is connecting. The daemon can, so it classifies every
//! connection here and Ferryx refuses before the broker sees the request.

use keyferryx_core::service::protocol::{Envelope, ErrorBody, Principal, Reply};
use keyferryx_core::service::{agent, Broker, CallerTrust};
use std::sync::Arc;

/// What a connection arrived on, as far as finding its process needs.
#[derive(Clone, Copy, Debug)]
pub enum PeerConnection {
    #[cfg(unix)]
    Unix(std::os::fd::RawFd),
    #[cfg(not(unix))]
    Loopback {
        peer: std::net::SocketAddr,
        listening: std::net::SocketAddr,
    },
}

/// How a connection's process relates to the daemon's panes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerStanding {
    /// It runs in a pane whose vault is off: nothing is served.
    Barred,
    /// It presents a pane's capability without running in that pane: nothing is served.
    Foreign,
    /// It cannot be tied to a pane and is not at a terminal of its own, as a detached child of
    /// a pane is: it is served as an unverified caller, so the owner is asked for anything a
    /// policy would allow silently, unless its capability vouches for it.
    Detached,
    /// A permitted pane, or a process at the owner's own terminal.
    Open,
}

/// The daemon's answer for connections; state is read on every request.
pub trait PeerGate: Send + Sync {
    /// Identifies the process behind a just-accepted connection. Blocking.
    fn accept(&self, connection: PeerConnection) -> Box<dyn GatedPeer>;
}

pub trait GatedPeer: Send + Sync {
    /// `principal` is the one the connection's capability names, if any. Blocking.
    fn standing(&self, principal: Option<&str>) -> PeerStanding;
}

/// Whether nothing at all is served to a connection of this standing.
fn refuses(standing: PeerStanding) -> bool {
    matches!(standing, PeerStanding::Barred | PeerStanding::Foreign)
}

/// How far the broker trusts the connection. A process the daemon cannot tie to a pane is
/// unproven: a policy `allow` asks the owner for it, and listing what there is needs approval.
/// A capability it presents still vouches for it (the broker's own rule).
fn trust(standing: PeerStanding) -> CallerTrust {
    match standing {
        PeerStanding::Open => CallerTrust::Verified,
        PeerStanding::Detached | PeerStanding::Barred | PeerStanding::Foreign => {
            CallerTrust::Unverified
        }
    }
}

fn denied(id: String) -> Reply {
    Reply {
        id,
        result: None,
        error: Some(ErrorBody {
            code: "denied".to_owned(),
            message: "this process may not use the Ferryx vault".to_owned(),
            timeout: None,
        }),
    }
}

async fn standing(peer: &Arc<dyn GatedPeer>, principal: &Principal) -> PeerStanding {
    let peer = Arc::clone(peer);
    let principal = match principal {
        Principal::Anonymous => None,
        other => Some(other.as_str().to_owned()),
    };
    ferryx_foundation::task::spawn_blocking(move || peer.standing(principal.as_deref()))
        .await
        // A check that did not run proves nothing about the peer.
        .unwrap_or(PeerStanding::Barred)
}

/// [`agent::handle_line`] behind the gate. A `hello` whose capability the peer may not use is
/// answered `denied` and leaves the connection anonymous.
pub(crate) async fn handle_line(
    broker: &Arc<Broker>,
    principal: &mut Principal,
    line: &str,
    transport_token: Option<&str>,
    peer: Option<&Arc<dyn GatedPeer>>,
) -> Reply {
    let Some(peer) = peer else {
        return agent::handle_line(broker, principal, line, transport_token).await;
    };
    // A line that is no envelope is answered by the broker's own parser.
    let Ok(request) = serde_json::from_str::<Envelope>(line) else {
        return agent::handle_line(broker, principal, line, transport_token).await;
    };
    let hello = request.method == "hello";
    let standing_now = standing(peer, principal).await;
    if refuses(standing_now) {
        return denied(request.id);
    }
    let reply = agent::handle_line_as(
        broker,
        principal,
        line,
        transport_token,
        trust(standing_now),
    )
    .await;
    if hello && refuses(standing(peer, principal).await) {
        *principal = Principal::Anonymous;
        return denied(request.id);
    }
    reply
}

#[cfg(test)]
#[path = "peer_gate_tests.rs"]
mod tests;
