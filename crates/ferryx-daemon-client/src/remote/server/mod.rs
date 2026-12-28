pub mod browser_routes;
pub mod device_pairing;
pub mod supervisor_api;

pub use crate::remote::server::browser_routes::{
    BROWSER_HANDOFF_CAPABILITY, BROWSER_REMOTE_CAPABILITY,
};
pub use crate::remote::server::device_pairing::valid_socket_target;
