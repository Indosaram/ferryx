//! How an attach session to a paired host was dialed. A resumable mux carries it, because the
//! route changes under the stream.

use crate::home_relay::HomeRelay;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttachPath {
    Lan,
    Direct,
    Tailscale,
    SshForward,
    Relay,
}

impl AttachPath {
    pub fn tie_break_rank(self) -> u8 {
        match self {
            AttachPath::Lan => 0,
            AttachPath::Direct => 1,
            AttachPath::Tailscale => 2,
            AttachPath::SshForward => 3,
            AttachPath::Relay => 4,
        }
    }
}

/// Whether a relay session dialed to `home` (`None` is the canonical relay) may still take new
/// requests to `host_id`.
pub type HomeCurrency = fn(&str, Option<&HomeRelay>) -> bool;

static HOME_CURRENCY: OnceLock<HomeCurrency> = OnceLock::new();

/// Installed by the owner of the saved home routes before it first records one. Until then no
/// home is known, so only a canonical session is current.
pub fn set_home_currency(currency: HomeCurrency) {
    let _ = HOME_CURRENCY.set(currency);
}

/// How a session was dialed: its path, the home node it used, and a direct path's epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialedVia {
    pub path: AttachPath,
    pub home: Option<HomeRelay>,
    pub direct_epoch: Option<u64>,
}

impl From<AttachPath> for DialedVia {
    fn from(path: AttachPath) -> Self {
        Self {
            path,
            home: None,
            direct_epoch: None,
        }
    }
}

impl DialedVia {
    /// Whether a new request may still use the session. A direct path outlives a relay move.
    pub fn is_current(&self, host_id: &str) -> bool {
        self.path != AttachPath::Relay
            || HOME_CURRENCY.get().map_or(self.home.is_none(), |currency| {
                currency(host_id, self.home.as_ref())
            })
    }
}
