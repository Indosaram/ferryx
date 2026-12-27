pub use ferryx_daemon::daemon::server::control_server::*;

use super::*;
use crate::daemon::control::{
    self, ControlFailure, ControlReply, ControlRequest, HelloReply, InventoryReply,
    ShutdownDecision, CODE_UPGRADE_UNSUPPORTED,
};

mod control_wire_tests;
