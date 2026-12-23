//! The portable half of the Ferryx attach channel: the `Noise_IK_25519_ChaChaPoly_BLAKE2s`
//! handshake and framed transport (`crypto`), the X25519 attach identity and its JSON form
//! (`identity`), and the client step that turns an open tunnel socket into an encrypted stream
//! (`client`).
//!
//! Nothing here persists keys or talks to a desktop store. The desktop app keeps its on-disk
//! identity and locking in `crates/ferryx-foundation/src/attach_identity.rs`; the mobile companion keeps
//! its own app-private storage in `mobile/src-tauri/src/attach_bridge.rs`.

pub mod client;
pub mod crypto;
pub mod identity;

pub use client::attach_opaque_session;
pub use crypto::{
    AttachError, AttachInitiator, AttachResponder, SecureStream, WebSocketByteStream,
    ATTACH_PROLOGUE_PREFIX, MAX_ATTACH_FRAME, MAX_HANDSHAKE_MESSAGE,
};
pub use identity::{
    generate_attach_identity, parse_attach_identity, serialize_attach_identity, AttachIdentity,
};
