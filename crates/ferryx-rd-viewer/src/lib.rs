//! Desktop remote-desktop viewer, media/mic/surface pipeline, display refresh, and transport orchestration.

#[cfg(feature = "desktop")]
pub mod display_refresh;

#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub use ferryx_rd_app::ipc_codec as codec;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub use ferryx_rd_app::ipc_stats as stats;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub use ferryx_rd_app::ipc_wire as wire;

#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod commands;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod host;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod host_mic;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod media;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod mic;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod probe;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod state;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod surface;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod transport;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod viewer;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod viewer_mic;

#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub use state::{end_pages_before, RdCaptureMode, RdCaptureTarget, RdPage, RemoteDesktopState};

#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
const _: () = assert!(wire::FRAME_KIND_CURSOR == media::FRAME_KIND_CURSOR);
