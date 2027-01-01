//! Input fencing (todo 12) for the daemon's local dispatch. The ownership
//! registry itself lives in the gateway crate
//! ([`ferryx_remote_gateway::remote::input_fence`]) so the phone sockets, the
//! paired-host machine transport and this dispatch share one process-wide
//! fence; this module re-exports it for the daemon's call sites.

pub use ferryx_remote_gateway::remote::input_fence::{
    classify_input, hold_while_connected, input_fence, input_held_details, InputDevice, InputFence, InputFenceVerdict,
    InputHolder, InputKind, INPUT_FENCING_CAPABILITY, INPUT_HELD_CODE, INPUT_HELD_MESSAGE,
    INPUT_OWNERSHIP_IDLE_TIMEOUT_SECS,
};
