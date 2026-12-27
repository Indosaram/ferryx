//! The daemon's own headless browser backend.
//!
//! All headless browser logic lives in `ferryx_browser_host::remote::headless_browser_backend`;
//! this module re-exports it and keeps only the gateway-router integration tests.

pub use ferryx_browser_host::remote::headless_browser_backend::*;

#[cfg(test)]
#[path = "headless_browser_route_tests.rs"]
mod route_tests;
