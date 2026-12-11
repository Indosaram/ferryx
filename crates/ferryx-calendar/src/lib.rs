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
//! caller enforces by calling a provider's write methods ([`Registry::provider`]) from its
//! approval path only.
//!
//! # Public API
//!
//! - [`CalendarProvider`]: `list_events(window)`, `free_busy(window)`, and the owner-approved
//!   writes `create_event` / `update_event` / `delete_event`. Implemented by
//!   [`providers::google::GoogleCalendar`], [`providers::microsoft::MicrosoftCalendar`],
//!   [`providers::caldav::CaldavCalendar`], [`providers::ics::IcsSubscription`] (read-only) and
//!   [`providers::eventkit::EventKitCalendar`] (macOS; [`CalendarError::Unavailable`] elsewhere).
//! - [`Registry`]: `new(path, secrets, http)`, `open_default(data_dir)` (the hub daemon and
//!   `ferryx-cli`: `<data_dir>/calendars.json` plus owner-only secret files under
//!   `<data_dir>/calendar-secrets/`), `connections`, `get`, `next_id`, `add(connection, secret)`,
//!   `remove(id)` (secret deleted too), `provider(id) -> Arc<dyn CalendarProvider>` and
//!   `events_in(window) -> CalendarRead` (events of every connection sorted by start, plus
//!   `(connection id, CalendarError)` failures; `CalendarRead::busy` merges busy time). The file
//!   is re-read on every call, so a CLI change is seen by a running daemon.
//! - [`SecretStore`]: `load` / `store` / `delete` by account ([`secret_account`]).
//!   [`FileSecretStore`] is the default (0700 dir, 0600 files on Unix); the hub may inject its
//!   own. [`MemorySecretStore`] is for tests.
//! - [`HttpClient`]: [`ReqwestHttp`] in production, [`FixtureHttp`] (recorded responses) in
//!   tests.
//! - [`cli`]: `run(registry, args)` is `ferryx-cli calendar <args>` on the terminal
//!   (`connect <provider> | list | disconnect <id>`); `parse` + `execute(registry, command, io)`
//!   take any [`cli::ConnectIo`].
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
pub use registry::{CalendarRead, Connection, Registry};
pub use secrets::{secret_account, FileSecretStore, MemorySecretStore, SecretStore};
