//! Owner-only remote Mail gateway (E2E Noise IK / authenticated loopback only).
//!
//! Exposes the daemon-owned mail store to the machine owner's paired phone or web client while
//! enforcing strict owner-only isolation:
//! - Mirror-scope and View-only devices are always refused (`403 MAIL_OWNER_ONLY`).
//! - Machine-to-machine peers (`account_machine_id.is_some()`) are always refused: mail belongs
//!   strictly to the owner's human-paired devices, never to peer fleet machines.
//! - Desktop local-filesystem methods (legacy DB import, OS file picker, system open/save) are
//!   refused over the remote API (`403 MAIL_REMOTE_FORBIDDEN`).
//! - Attachment downloads stream raw bytes strictly from `<data>/mail/AttachmentCache` using the
//!   shared canonical containment check (`daemon::mail_service::cached_attachment`) with zero host
//!   path disclosure and `X-Content-Type-Options: nosniff`.

/// Socket route a mail-events ticket must be minted against.
pub use ferryx_remote_core::gateway_targets::MAIL_EVENTS_SOCKET_TARGET;
