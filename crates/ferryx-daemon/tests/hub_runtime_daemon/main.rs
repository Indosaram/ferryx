#[path = "../nonremote_support/mod.rs"]
mod nonremote_support;

pub(crate) use nonremote_support::*;

mod tests;
mod chat_dispatch_tests;
mod chat_events_tests;
