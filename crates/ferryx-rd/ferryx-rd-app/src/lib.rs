//! Cross-platform ferryx-rd client orchestration.

mod abr;
pub mod agent_error;
pub mod agent_input;
#[cfg(feature = "agent")]
pub mod agent_server;
#[cfg(all(feature = "agent", feature = "ffmpeg"))]
pub mod agent_session;
mod audio;
mod audio_continuity;
mod audio_playback;
mod clipboard;
mod clock;
pub mod error;
mod frame_jpeg;
pub mod frame_queue;
mod input;
pub mod ipc_codec;
pub mod ipc_stats;
pub mod ipc_wire;
pub mod latency;
#[cfg(feature = "agent")]
pub mod mcp_server;
mod media;
mod pairing;
mod receiver_stats;
#[cfg(feature = "maho-relay")]
pub mod relay;
mod session;
pub mod share_grant;

pub use abr::*;
pub use agent_error::*;
pub use agent_input::*;
#[cfg(feature = "agent")]
pub use agent_server::*;
#[cfg(all(feature = "agent", feature = "ffmpeg"))]
pub use agent_session::*;
pub use audio::*;
pub use clipboard::*;
pub use error::*;
pub use frame_jpeg::*;
pub use input::*;
pub use latency::*;
#[cfg(feature = "agent")]
pub use mcp_server::*;
pub use media::*;
pub use pairing::*;
pub use receiver_stats::{
    ReceiverSnapshot, RECEIVER_REORDER_GRACE, RECEIVER_STATS_WINDOW, RECEIVER_TELEMETRY_CAPACITY,
};
pub use session::*;
