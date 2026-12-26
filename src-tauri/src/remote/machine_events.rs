pub use ferryx_remote_gateway::remote::machine_events::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    parking_lot::Mutex,
    serde_json::{json, Value},
    std::sync::Arc,
    tokio::sync::broadcast,
};

#[cfg(test)]
#[path = "machine_event_cancellation_tests.rs"]
mod machine_event_cancellation_tests;
#[cfg(all(test, unix))]
#[path = "machine_event_prompt_push_tests.rs"]
mod machine_event_prompt_push_tests;
#[cfg(test)]
#[path = "machine_event_snapshot_race_tests.rs"]
mod machine_event_snapshot_race_tests;
