pub mod billing;
pub mod browser_sync;
pub mod continuity;
pub mod deletion;
pub use ferryx_remote_core::{direct_lease, enroll_client, offer_sink, origin};
pub mod install_keys;
pub mod machine_requests;
pub mod mail_alerts;
pub mod mail_sync;
pub mod mailer;
pub mod peer_record;
pub mod relay_routes;
pub mod service;
pub mod sidebar_doc;
pub mod store;
pub mod supervisor_bots;
pub mod supervisor_lease;

#[cfg(test)]
#[path = "../tests/support/hermetic_home.rs"]
mod hermetic_home;

#[cfg(test)]
mod onboarding_tests;

#[cfg(test)]
mod identity_tests;

#[cfg(test)]
mod device_takeover_tests;
