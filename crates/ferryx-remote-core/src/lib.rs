//! The remote core below the gateway: the multiplexed encrypted tunnel, the attach session split,
//! the machine rejection type and the self-contained wire and viewer helpers. `ferryx`'s `remote`
//! re-exports these modules.

pub mod attached_via;
pub mod design_mode;
pub mod home_relay;
pub mod local_hostname;
pub mod machine_error;
pub mod relay_mux;
pub mod resume_pipe;
pub mod sealed_offer;
pub mod session_transport;
pub mod sync_gate;
pub mod tcp_keepalive;
pub mod terminal_wire;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod viewer_outbox;
