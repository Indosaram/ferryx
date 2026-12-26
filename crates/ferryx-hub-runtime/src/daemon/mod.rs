//! Supervisor lease state machine and relay lease client, plus internal facades for lower
//! daemon crates.

pub mod supervisor_lease_client;
pub mod supervisor_lease_role;

pub(crate) use ferryx_daemon_client::daemon::{
    agent_state, handover, protocol, session_service,
};
pub(crate) mod client {
    pub use ferryx_daemon_client::daemon::client::*;
    pub type DaemonClient =
        ferryx_daemon_client::daemon::client::DaemonClient<RegisteredLifecycle>;
}
pub(crate) use ferryx_daemon_client::daemon::handover as handover_transaction;
pub(crate) use ferryx_foundation::logging;
pub(crate) use ferryx_remote_gateway::daemon::{
    agent_observer, resource_usage, workspace_service,
};

#[cfg(feature = "mail")]
pub(crate) mod mail_service {
    pub use crate::hub_mail_source::HubMailSource;
}
