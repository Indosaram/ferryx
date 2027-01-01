//! The phone's own mail store: everything that hosts `ferryx-mail` on this device.
//!
//! The apps reach it through the methods of [`commands::MailAccess`]. A webview needs the
//! per-launch token for that, which [`gate`] serves to the bundled app origin only.

pub mod alerts;
pub mod arrivals;
#[cfg(target_os = "android")]
pub(crate) mod arrivals_android;
#[cfg(target_os = "ios")]
mod arrivals_ios;
pub mod attachments;
pub mod commands;
pub mod delivery;
pub mod events;
pub mod gate;
pub mod inbound;
pub mod keystore;
pub mod lifecycle;
#[cfg(target_os = "ios")]
pub mod lifecycle_ios;
pub mod notices;
#[cfg(target_os = "android")]
mod notices_android;
#[cfg(target_os = "ios")]
mod notices_ios;
pub mod oauth;
#[cfg(target_os = "android")]
mod oauth_android;
#[cfg(target_os = "ios")]
mod oauth_ios;
pub mod shell;
