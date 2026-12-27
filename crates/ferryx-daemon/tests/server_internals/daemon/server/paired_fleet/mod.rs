pub use ferryx_daemon::daemon::server::paired_fleet::*;

use super::{emit_panel_resync, DaemonServer, SUPERVISOR_PANEL_EVENT};
use crate::daemon::protocol::DaemonRemoteEvent;
use crate::paired_host::fleet_watcher::{FleetChange, PairedFleetWatcher};
use ferryx_hub_proto::supervisor::panel_contract::{
    AttentionGroup, FleetSession, HealthKind, SessionRef,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use tokio::sync::broadcast;

mod tests;
