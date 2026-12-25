//! Terminal types that the terminal backend and the native terminal share. Both depend on this
//! crate, so neither has to import the other for them.

pub mod preferences;
pub mod protocol;
pub mod remote_status_key;
pub mod session;
