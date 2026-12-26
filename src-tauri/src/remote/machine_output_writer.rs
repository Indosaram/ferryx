pub use ferryx_remote_gateway::remote::server::machine_output_writer::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    crate::terminal::output_hub::machine_output::{MachineOutputError, MACHINE_FRAME_OVERHEAD},
    axum::extract::ws::Message,
    futures_util::{Sink, SinkExt},
    std::time::Duration,
    tokio::sync::watch,
};

#[cfg(test)]
#[path = "machine_output_writer_tests.rs"]
mod tests;
