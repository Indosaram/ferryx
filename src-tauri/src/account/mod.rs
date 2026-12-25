pub mod billing;
pub mod browser_sync;
pub mod continuity;
pub mod deletion;
pub mod enroll_client;
pub mod install_keys;
pub mod machine_requests;
pub mod mailer;
pub mod offer_sink;
pub mod origin;
pub mod peer_record;
pub mod relay_routes;
pub mod service;
pub mod sidebar_doc;
pub mod store;
pub mod supervisor_bots;
pub mod supervisor_lease;

#[cfg(test)]
mod onboarding_tests;

#[cfg(test)]
mod identity_tests;

#[cfg(test)]
mod device_takeover_tests;
