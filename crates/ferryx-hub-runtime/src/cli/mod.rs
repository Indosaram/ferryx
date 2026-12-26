//! Supervisor CLI commands (`ferryx supervisor ...`, `ferryx hub ...`) and internal facades.

pub mod core_tools;
pub mod supervisor_bots;
pub mod supervisor_dispatch;
pub mod supervisor_engine;
pub mod supervisor_goal;
pub mod supervisor_request;

pub(crate) use ferryx_remote_core::billing;

#[cfg(feature = "calendar")]
pub(crate) mod calendar {
    pub use crate::calendar_store::{open_registry, run_secretary_cli};
}
