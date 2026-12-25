//! What a paired-host request fails with. `ferryx`'s `paired_host::client` re-exports it and owns
//! the conversions from backend errors.

use ferryx_remote_core::machine_error::MachineError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientError {
    pub code: String,
    pub machine_error: Option<Box<MachineError>>,
    pub request_id: Option<String>,
    pub ambiguous: bool,
}
impl ClientError {
    pub fn local(code: &str) -> Self {
        Self {
            code: code.into(),
            machine_error: None,
            request_id: None,
            ambiguous: false,
        }
    }
    /// A transport failure: the request never reached a decision on the host.
    ///
    /// The code stays `HOST_UNAVAILABLE` (callers branch on it) and `machine_error` stays
    /// `None`, so every "is this a transport failure?" predicate keeps its meaning — the
    /// host answered nothing, so nothing may be relabeled as definitive. The cause is
    /// logged at the failure site instead, because a bare `HOST_UNAVAILABLE` cannot
    /// distinguish a refused dial from a reset mid-body.
    pub fn transport_unavailable(cause: impl std::fmt::Display) -> Self {
        tracing::warn!(%cause, "paired host transport unavailable");
        Self::local("HOST_UNAVAILABLE")
    }
    /// R5-N3: a structured machine rejection is definitive — the remote
    /// processed and refused the request, so it must stay non-ambiguous.
    /// Only transport/decode uncertainty (no machine_error) may be relabeled.
    pub fn relabel_transport_uncertainty(&mut self, request_id: &str) {
        self.request_id = Some(request_id.to_string());
        if self.machine_error.is_none() {
            self.ambiguous = true;
        }
    }
}
