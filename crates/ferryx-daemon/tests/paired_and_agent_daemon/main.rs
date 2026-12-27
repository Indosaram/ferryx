#[path = "../nonremote_support/mod.rs"]
mod nonremote_support;

pub(crate) use nonremote_support::*;

mod status_projection_invariants_tests;
mod client_tests;
#[cfg(unix)]
mod native_operation_tests;
#[cfg(unix)]
mod process_tests;
mod proxy_tests;
mod rollout_tests;
mod daemon_route_tests;
mod tunnel_refusals_tests;
#[cfg(unix)]
mod broker_handover_tests;
