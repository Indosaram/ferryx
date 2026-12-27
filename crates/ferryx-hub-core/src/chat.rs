//! Conversation contracts every hub crate shares: sessions, routing, turn state, and the messenger
//! adapter interface.
pub mod adapter;
pub mod fence;
pub mod mrkdwn;
pub mod notice;
pub mod router;
pub mod session;
pub mod turn_outcome;
pub mod turns;
