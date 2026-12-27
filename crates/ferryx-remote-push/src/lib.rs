//! Mobile push subsystem below the remote gateway: APNs token signing and delivery,
//! persisted subscription and E2EE seal-sequence store, and the serialized push actor.
//! `ferryx`'s `remote::{apns, push, push_actor}` re-export and adapt these modules.

pub mod apns;
pub mod push;
pub mod push_actor;
