//! Ferryx PTY keeper.
//!
//! The keeper owns `portable_pty` masters so a terminal session's child processes and their PTY
//! file descriptors survive an abnormal daemon exit. It is deliberately FFI-free: it never links
//! or calls `libghostty-vt` and never parses terminal output. Bytes are opaque here. Checkpoints
//! are produced by the daemon (which does parse) and transported by the keeper.
//!
//! Wire framing deliberately mirrors the daemon's handover wire (`daemon/handover_wire.rs`): the
//! same 60-byte header layout and the same `SCM_RIGHTS` attachment for descriptors. It is copied
//! rather than imported because the daemon is a Tauri library crate that this binary must not link.
//!
//! The keeper itself is Unix-only. On every other target this crate builds only [`rawlog`], whose
//! heap backing the daemon's output hub uses on all platforms.

#[cfg(unix)]
pub mod budget;
#[cfg(unix)]
pub mod bytelog;
#[cfg(unix)]
pub mod checkpoint;
#[cfg(unix)]
pub mod endpoint;
#[cfg(unix)]
pub mod epoch;
#[cfg(unix)]
pub mod error;
#[cfg(unix)]
pub mod handoff;
#[cfg(unix)]
pub mod install;
#[cfg(unix)]
pub mod keeper;
#[cfg(unix)]
pub mod protocol;
pub mod rawlog;
#[cfg(unix)]
pub mod replay;
#[cfg(unix)]
pub mod session;

#[cfg(unix)]
pub mod server;

#[cfg(unix)]
pub use budget::{MemoryBudget, BUDGET_AGGREGATE_BYTES, REPLAY_AGGREGATE_BYTES};
#[cfg(unix)]
pub use checkpoint::{Checkpoint, CheckpointStore, CheckpointUpload};
#[cfg(unix)]
pub use epoch::EpochFence;
#[cfg(unix)]
pub use error::{KeeperError, KeeperErrorCode};
#[cfg(unix)]
pub use keeper::Keeper;
#[cfg(unix)]
pub use protocol::{Frame, Kind, PeerCredentials};
pub use rawlog::{RawLog, RawLogError, RawLogGap, RawLogReader};
#[cfg(unix)]
pub use replay::{ReplayGap, ReplayLog};
#[cfg(unix)]
pub use session::SessionState;

/// Wire protocol major version. The protocol is additive-only within a major version: the daemon
/// must understand every keeper generation it may meet, so a new verb or payload field must not
/// change the meaning of an existing one.
pub const PROTOCOL_MAJOR: u16 = 1;
pub const PROTOCOL_MINOR: u16 = 0;

/// Reported through `HELLO_ACK` and recorded in the keeper's install directory name so a daemon
/// can tell generations apart without connecting twice.
pub const KEEPER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default capacity of a [`ReplayLog`] (8 MiB). The keeper's per-session charge is
/// [`keeper::SESSION_RESERVATION_BYTES`], the size of the session's mapped output log.
pub const REPLAY_SESSION_BYTES: usize = 8 * 1024 * 1024;

/// The one capability this keeper advertises in `HELLO_ACK`.
///
/// A daemon that sees it may rely on every destructive read naming an epoch: `REPLAY`, `HEAD` and
/// `CHECKPOINT_QUERY` all accept one and refuse an epoch a successor already replaced. The flag is
/// gated on the daemon side actually reading through the fenced forms, so it is advertised only
/// because `.omo/evidence/keeper-concurrency/REPLY-daemon-fenced-reads.md` records that audit.
pub const CAPABILITY_EPOCH_FENCED_CHECKPOINT: &str = "epoch-fenced-checkpoint-v1";

/// Advertised by a keeper that serves `ACQUIRE_PTY` / `RELEASE_PTY`: a daemon may take over reading
/// a session's PTY into the keeper-owned shared output log ([`handoff`]). A daemon that does not see
/// it keeps paging output with `REPLAY`.
pub const CAPABILITY_FD_HANDOFF: &str = "fd-handoff-v1";

/// Advertised by a keeper that accepts `CHECKPOINT_INSTALL` with one descriptor instead of base64
/// `data`: a shared-memory object whose first `totalBytes` bytes are the checkpoint. The keeper copies
/// it once instead of parsing and decoding it out of JSON. A daemon that does not see it uploads
/// base64 chunks as before.
pub const CAPABILITY_CHECKPOINT_FD: &str = "checkpoint-fd-v1";
