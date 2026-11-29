//! Single-writer broker with strictly separated agent and owner surfaces.

pub mod agent;
pub mod broker;
pub mod identity_broker;
pub mod owner;
pub mod protocol;
pub mod server;
pub mod transport;

pub use agent::AgentMethod;
pub use broker::{Broker, BrokerConfig, BrokerError};
pub use identity_broker::{device_id, identity_store};
pub use protocol::{Envelope, ErrorBody, Principal, Reply};
pub use server::{default_endpoints, start_all, stop_all};

/// Key under which registered agent capabilities are persisted in store meta.
pub const CAPABILITY_KEY: &str = "agent_capabilities";

/// Key under which session capabilities are persisted in store meta.
pub const SESSION_CAPABILITY_KEY: &str = "session_capabilities";
