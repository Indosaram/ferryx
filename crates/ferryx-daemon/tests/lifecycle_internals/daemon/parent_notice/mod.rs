pub use ferryx_daemon::daemon::parent_notice::*;

use crate::agent_control::parent_watch::{
    ChildFacts, ParentNotice, ParentPresence, ParentWatchConfig, ParentWatchDriver, WatchSource,
};
use crate::remote::RemoteGatewayState;
use std::sync::{Arc, Weak};

mod tests;
