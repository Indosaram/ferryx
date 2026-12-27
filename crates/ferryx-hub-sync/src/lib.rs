//! Multi-machine FTS5 memory store and append-only session event sync.
#![deny(clippy::print_stdout)]

#[allow(unused_imports)]
pub(crate) use ferryx_hub_core::{
    error, hub_env, running_bot, storage, supervisor_home, text_guard, HubError, Result,
};

pub mod sync;
