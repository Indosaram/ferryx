//! The scope the api_catalog suite resolves through `super::*`.

pub use ferryx_remote_gateway::remote::api_catalog::*;

#[path = "api_catalog_tests.rs"]
mod tests;
