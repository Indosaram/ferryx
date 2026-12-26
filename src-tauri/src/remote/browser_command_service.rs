//! One browser command on a paired host, forwarded over the relay the remote UI already uses.
//!
//! All pure forwarding logic lives in `ferryx_browser_host::remote::browser_command_service`;
//! this module keeps only the thin `RemoteGatewayState` adapter signature.

use std::sync::Arc;

use crate::daemon::protocol::DaemonResponse;
use crate::remote::browser_backend::BrowserCommandContext;
use crate::remote::state::RemoteGatewayState;

pub use ferryx_browser_host::remote::browser_command_service::*;

/// Forward one browser command to a paired host. Executes once: a lost answer is
/// `OPERATION_OUTCOME_UNKNOWN` and is not sent again, because a mutation may have applied.
pub(crate) async fn forward_browser(
    _state: &Arc<RemoteGatewayState>,
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    ctx: BrowserCommandContext,
) -> DaemonResponse {
    forward_browser_context(hosts, host_id, ctx).await
}
