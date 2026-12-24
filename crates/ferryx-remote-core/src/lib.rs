//! The remote core below the gateway: the multiplexed encrypted tunnel, the attach session split
//! and the machine rejection type. `ferryx`'s `remote` re-exports these modules.

pub mod machine_error;
pub mod relay_mux;
pub mod session_transport;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
