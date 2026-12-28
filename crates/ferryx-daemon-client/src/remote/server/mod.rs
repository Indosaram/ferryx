pub mod browser_routes;
pub mod device_pairing;
pub mod supervisor_api;

pub use crate::remote::server::browser_routes::{
    BROWSER_AGENT_CAPABILITY, BROWSER_AGENT_SOCKET_TARGET, BROWSER_HANDOFF_CAPABILITY,
    BROWSER_REMOTE_CAPABILITY, OPERATION_OUTCOME_UNKNOWN,
};
pub use crate::remote::server::device_pairing::valid_socket_target;
