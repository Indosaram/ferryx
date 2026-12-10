//! Calendar connectors for the Ferryx supervisor.
//!
//! One [`CalendarProvider`] trait over every calendar the owner can connect: Google Calendar
//! (OAuth loopback + PKCE), Microsoft 365 / Outlook (Microsoft Graph, OAuth device code),
//! CalDAV (iCloud with an app-specific password, Fastmail, Nextcloud), read-only ICS / webcal
//! subscriptions, and on macOS every account of the Calendar app through EventKit. Off macOS the
//! EventKit provider reports itself unavailable; every other provider works everywhere.
//!
//! Connections live in a [`Registry`]: a JSON file of non-secret metadata, with every token or
//! password in an injected [`SecretStore`] (the hub implements it over its secret store; nothing
//! here writes a secret to a file or the environment). Reads are the supervisor's to make; a
//! write (create, update, delete) is only ever made for an action the owner approved, which the
//! caller enforces by going through [`Registry::writer`] from its approval path only.
//!
//! # Public API
//!
//! - [`CalendarProvider`]: `list_events(window)`, `free_busy(window)`, and the owner-approved
//!   writes `create_event` / `update_event` / `delete_event`. Implemented by
//!   [`providers::google::GoogleCalendar`], [`providers::microsoft::MicrosoftCalendar`],
//!   [`providers::caldav::CaldavCalendar`], [`providers::ics::IcsSubscription`] (read-only) and
//!   [`providers::eventkit::EventKitCalendar`] (macOS; [`CalendarError::Unavailable`] elsewhere).
//! - [`Registry`]: `open(path, secrets, http)`, `connections`, `add`, `remove`, `provider`,
//!   `writer(id)` and `read(window) -> CalendarRead` (events of every connection plus per
//!   connection [`ReadFailure`]s; `CalendarRead::busy` merges busy time).
//! - [`SecretStore`]: `load` / `store` / `delete` by account ([`secret_account`]); the hub
//!   implements it. [`MemorySecretStore`] is for tests.
//! - [`HttpClient`]: [`ReqwestHttp`] in production, [`FixtureHttp`] (recorded responses) in
//!   tests.
//! - [`cli`]: `parse(words after "calendar")` and `run(registry, command, io)` for
//!   `ferryx-cli calendar connect <provider> | list | disconnect <id>`; the binary supplies a
//!   [`cli::ConnectIo`] (prompt, password input, environment).
//! - [`oauth`]: Google loopback + PKCE and Microsoft device-code sign-in, token refresh. The
//!   OAuth client ids are the owner's own app registrations, read from
//!   `FERRYX_CALENDAR_GOOGLE_CLIENT_ID` / `FERRYX_CALENDAR_GOOGLE_CLIENT_SECRET` /
//!   `FERRYX_CALENDAR_MS_CLIENT_ID` at connect time only.
//! - [`ics_parse`]: RFC 5545 reading (common RRULE subset) and writing.
pub mod cli;
pub mod http;
pub mod ics_parse;
pub mod model;
pub mod oauth;
pub mod provider;
pub mod providers;
pub mod registry;
pub mod secrets;
mod xml;

pub use http::{FixtureHttp, HttpClient, HttpRequest, HttpResponse, ReqwestHttp};
pub use model::*;
pub use provider::CalendarProvider;
pub use registry::{CalendarRead, Connection, ReadFailure, Registry};
pub use secrets::{secret_account, MemorySecretStore, SecretStore};
