//! Safe libghostty-vt Native Terminal Engine Adapter (Phase 1).
//!
//! Provides a safe Rust boundary over the pinned static `libghostty-vt.a` C API.
//! All native resources are managed via Rust RAII (`Drop`), typed errors are returned,
//! inputs are validated at the Rust boundary, and foreign render state data is
//! deterministically copied into Rust owned data structures.

mod bell;
mod cell_extractor;
#[cfg(feature = "native-terminal")]
pub mod child_surface;
mod color;
#[cfg(feature = "native-terminal")]
pub mod composition;
pub mod compression;
mod cursor;
mod engine;
mod error;
#[cfg(feature = "native-terminal")]
pub mod focus_gesture;
mod guards;
mod images;
#[cfg(feature = "native-terminal")]
mod input;
mod key;
mod key_encoder;
mod lifecycle;
mod mouse;
mod mouse_encoder;
pub mod paste;
mod placeholders;
#[cfg(feature = "native-terminal")]
pub mod platform;
mod png_decoder;
mod program_status;
mod queries;
mod render_pass;
#[cfg(feature = "native-terminal")]
pub mod renderer;
#[cfg(feature = "native-terminal")]
mod scroll;
mod search;
mod selection;
mod snapshot;
pub mod snapshot_codec;
#[cfg(feature = "native-terminal")]
pub mod snapshot_slot;
#[cfg(feature = "native-terminal")]
mod surface_adapter;
#[cfg(feature = "native-terminal")]
pub(crate) mod surface_error;
#[cfg(feature = "native-terminal")]
pub mod surface_host;
#[cfg(feature = "native-terminal")]
pub mod surface_shell;
#[cfg(feature = "native-terminal")]
mod surface_snapshot;
mod sys;
mod terminal;
pub mod thread_ownership;
mod url;
mod viewport;
mod vt_format;
#[cfg(feature = "native-terminal")]
pub mod wheel;

pub use color::ColorRgb;
#[cfg(feature = "native-terminal")]
pub use composition::{
    CellMetrics, CompositorTargetKind, LogicalBounds, PhysicalBounds, PlatformCompositorDescriptor,
    SurfaceCompositionLayout,
};
pub use compression::{CompressionScheduler, CompressionStep, MemoryUsage};
pub use cursor::{CursorSnapshot, CursorState, CursorVisualStyle};
pub use engine::TerminalEngine;
pub use error::NativeTerminalError;
pub use images::{ImagePlacementSnapshot, TerminalImage};
#[cfg(feature = "native-terminal")]
pub use input::NativeTerminalInput;
pub use key::{KeyAction, KeyCode, KeyEvent, KeyModifiers};
pub use mouse::{MouseAction, MouseButton, MouseEvent, MousePosition, MouseRendererSize};
pub use paste::{
    classify_paste, encode_non_bracketed_multiline, quote_url_for_prompt, render_visible_preview,
    sanitize_paste_text, PasteContext, PasteDecision, PasteHazard, LARGE_PASTE_BYTES,
};
pub use program_status::{
    ProgramStatusEvent, ProgramStatusKind, ProgramStatusReport, ProgramStatusSink,
    ProgramStatusState, PromptKind,
};
#[cfg(feature = "native-terminal")]
pub use renderer::{
    canonical_scenario, GlyphAtlasStats, NativeTerminalRenderer, OffscreenFrame, RendererConfig,
    SelectionSnapshot,
};
#[cfg(feature = "native-terminal")]
pub use scroll::{
    compute_attention_frame_rects, compute_scrollbar_overlay_rect, macos_wheel_scroll_rows,
    native_wheel_dispatch, NativeWheelDispatch, ScrollbarOverlayState, ATTENTION_FRAME_COLOR,
    ATTENTION_FRAME_THICKNESS_LOGICAL_PX, ATTENTION_HALO_COLOR,
};
pub use search::ghostty_search_eligible;
pub use snapshot::{CellSnapshot, CellWide, RenderSnapshot};
pub use snapshot_codec::{
    decode_terminal_snapshot, encode_terminal_snapshot, encode_terminal_snapshot_buf,
    encode_terminal_snapshot_to_writer, validate_snapshot_bounds, validate_snapshot_envelope,
    DecodedTerminal, IncrementalSnapshotDecoder, SnapshotCodecOptions,
    DEFAULT_MAX_SNAPSHOT_WIRE_BYTES, KITTY_GRAPHICS_IN_SNAPSHOT_SUPPORTED, SNAPSHOT_MAGIC,
    SNAPSHOT_VERSION_CURRENT,
};
#[cfg(test)]
pub(crate) use terminal::instances_created_on_this_thread;
pub use terminal::NativeTerminal;
pub use viewport::{ScrollViewport, ScrollbarState};
#[cfg(feature = "native-terminal")]
pub use wheel::{compute_wheel_outcome, TerminalWheelOutcome};
