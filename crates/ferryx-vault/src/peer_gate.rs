//! Who is on the other end of an agent-surface connection, and what it may ask.
//!
//! The broker treats a connection without a capability as `anonymous`, which a wildcard rule may
//! allow, and it cannot see which process is connecting. The daemon can, so it classifies every
//! connection here and Ferryx refuses before the broker sees the request.

use keyferryx_core::service::protocol::{Envelope, ErrorBody, Principal, Reply};
use keyferryx_core::service::{agent, Broker};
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
    /// a pane is: without a capability nothing that policy could allow silently is served.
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

/// Methods that release a secret, or list what there is, without asking the owner.
const SILENT_METHODS: [&str; 8] = [
    "list_items",
    "request_lease",
    "exec",
    "http_request",
    "use.http",
    "use.run",
    "use.fill",
    "browser_fill",
];

fn refuses(standing: PeerStanding, method: &str, has_capability: bool) -> bool {
    match standing {
        PeerStanding::Barred | PeerStanding::Foreign => true,
        PeerStanding::Detached => !has_capability && SILENT_METHODS.contains(&method),
        PeerStanding::Open => false,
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
    let has_capability = !matches!(principal, Principal::Anonymous);
    if refuses(
        standing(peer, principal).await,
        &request.method,
        has_capability,
    ) {
        return denied(request.id);
    }
    let reply = agent::handle_line(broker, principal, line, transport_token).await;
    if hello && refuses(standing(peer, principal).await, "hello", true) {
        *principal = Principal::Anonymous;
        return denied(request.id);
    }
    reply
}

#[cfg(test)]
#[path = "peer_gate_tests.rs"]
mod tests;
