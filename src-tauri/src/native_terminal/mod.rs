//! Safe libghostty-vt Native Terminal Engine Adapter (Phase 1).
//!
//! Provides a safe Rust boundary over the pinned static `libghostty-vt.a` C API.
//! All native resources are managed via Rust RAII (`Drop`), typed errors are returned,
//! inputs are validated at the Rust boundary, and foreign render state data is
//! deterministically copied into Rust owned data structures.

// The headless half lives in `ferryx-native-vt`; these keep its module paths resolving here.
#[cfg(feature = "native-terminal")]
use ferryx_native_vt::{
    bell, color, cursor, engine, error, images, key, mouse, snapshot, terminal, viewport,
};
pub use ferryx_native_vt::{compression, paste, snapshot_codec, thread_ownership};

#[cfg(feature = "native-terminal")]
pub mod child_surface;
#[cfg(feature = "native-terminal")]
pub mod composition;
#[cfg(feature = "native-terminal")]
pub mod focus_gesture;
#[cfg(feature = "native-terminal")]
mod input;
#[cfg(feature = "native-terminal")]
pub mod platform;
#[cfg(feature = "native-terminal")]
pub mod renderer;
#[cfg(feature = "native-terminal")]
mod scroll;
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
#[cfg(feature = "native-terminal")]
pub mod wheel;

#[cfg(feature = "native-terminal")]
pub use composition::{
    CellMetrics, CompositorTargetKind, LogicalBounds, PhysicalBounds, PlatformCompositorDescriptor,
    SurfaceCompositionLayout,
};
#[cfg(feature = "native-terminal")]
pub use input::NativeTerminalInput;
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
#[cfg(feature = "native-terminal")]
pub use wheel::{compute_wheel_outcome, TerminalWheelOutcome};
pub use ferryx_native_vt::{
    ColorRgb, CompressionScheduler, CompressionStep, MemoryUsage, CursorSnapshot, CursorState, CursorVisualStyle, TerminalEngine, NativeTerminalError, ImagePlacementSnapshot, TerminalImage, KeyAction, KeyCode, KeyEvent, KeyModifiers, MouseAction, MouseButton, MouseEvent, MousePosition, MouseRendererSize, classify_paste, encode_non_bracketed_multiline, quote_url_for_prompt, render_visible_preview, sanitize_paste_text, PasteContext, PasteDecision, PasteHazard, LARGE_PASTE_BYTES, ProgramStatusEvent, ProgramStatusKind, ProgramStatusReport, ProgramStatusSink, ProgramStatusState, PromptKind, ghostty_search_eligible, CellSnapshot, CellWide, RenderSnapshot, decode_terminal_snapshot, encode_terminal_snapshot, encode_terminal_snapshot_buf, encode_terminal_snapshot_to_writer, validate_snapshot_bounds, validate_snapshot_envelope, DecodedTerminal, IncrementalSnapshotDecoder, SnapshotCodecOptions, DEFAULT_MAX_SNAPSHOT_WIRE_BYTES, KITTY_GRAPHICS_IN_SNAPSHOT_SUPPORTED, SNAPSHOT_MAGIC, SNAPSHOT_VERSION_CURRENT, NativeTerminal, ScrollViewport, ScrollbarState,
};
#[cfg(test)]
pub(crate) use ferryx_native_vt::instances_created_on_this_thread;
