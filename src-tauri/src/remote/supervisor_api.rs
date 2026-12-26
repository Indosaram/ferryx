//! Re-export of [`ferryx_hub_runtime::remote::server::supervisor_api`] plus `DaemonServer`-coupled
//! HTTP route tests.

pub use ferryx_hub_runtime::remote::server::supervisor_api::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::*,
    crate::hub_runtime::{HubStartError, LanePauseError},
};

#[cfg(test)]
#[path = "supervisor_api_tests.rs"]
mod tests;
