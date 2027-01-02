//! Portable supervisor checkpoint export, import, and archived-goal adoption.
#![deny(clippy::print_stdout)]

#[cfg(any(test, feature = "test-support"))]
#[allow(unused_imports)]
pub(crate) use ferryx_hub_core::test_dirs;
#[allow(unused_imports)]
pub(crate) use ferryx_hub_core::{
    archive, child_env, error, holder, hub_env, running_bot, runtime_signals, staged_swap, storage,
    supervisor_home, text_guard, HubError, Result,
};
#[allow(unused_imports)]
pub(crate) use ferryx_hub_engine::{cron_pin, goals, lanes, schedule, supervisor};

pub mod adoption;
pub mod checkpoint;
pub mod checkpoint_import;
pub mod group_handoff;
