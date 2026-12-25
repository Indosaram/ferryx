//! Safe libghostty-vt Native Terminal Engine Adapter (Phase 1).
//!
//! Provides a safe Rust boundary over the pinned static `libghostty-vt.a` C API.
//! All native resources are managed via Rust RAII (`Drop`), typed errors are returned,
//! inputs are validated at the Rust boundary, and foreign render state data is
//! deterministically copied into Rust owned data structures.

// The headless half lives in `ferryx-native-vt`; these keep its module paths resolving here.
#[cfg(feature = "native-terminal")]
use ferryx_native_vt::{bell, engine, error, snapshot, terminal};
#[cfg(all(test, feature = "native-terminal"))]
use ferryx_native_vt::{color, cursor};
pub use ferryx_native_vt::{compression, paste, snapshot_codec, thread_ownership};

#[cfg(feature = "native-terminal")]
pub use ferryx_native_terminal::child_surface;
#[cfg(feature = "native-terminal")]
pub use ferryx_native_terminal::composition;
#[cfg(feature = "native-terminal")]
pub use ferryx_native_terminal::focus_gesture;
#[cfg(feature = "native-terminal")]
use ferryx_native_terminal::input;
#[cfg(feature = "native-terminal")]
pub mod platform;
#[cfg(feature = "native-terminal")]
pub use ferryx_native_terminal::renderer;
#[cfg(feature = "native-terminal")]
use ferryx_native_terminal::scroll;
#[cfg(feature = "native-terminal")]
pub use ferryx_native_terminal::snapshot_slot;
#[cfg(feature = "native-terminal")]
mod surface_adapter;
#[cfg(feature = "native-terminal")]
pub(crate) use ferryx_native_terminal::surface_error;
#[cfg(feature = "native-terminal")]
pub mod surface_host;
#[cfg(feature = "native-terminal")]
pub mod surface_shell;
#[cfg(feature = "native-terminal")]
use ferryx_native_terminal::surface_snapshot;
#[cfg(feature = "native-terminal")]
pub use ferryx_native_terminal::wheel;

#[cfg(feature = "native-terminal")]
pub use composition::{
    CellMetrics, CompositorTargetKind, LogicalBounds, PhysicalBounds, PlatformCompositorDescriptor,
    SurfaceCompositionLayout,
};
pub use ferryx_native_vt::bell::DesktopNotificationEvent;
#[cfg(test)]
pub(crate) use ferryx_native_vt::instances_created_on_this_thread;
pub use ferryx_native_vt::{
    classify_paste, decode_terminal_snapshot, encode_non_bracketed_multiline,
    encode_terminal_snapshot, encode_terminal_snapshot_buf, encode_terminal_snapshot_to_writer,
    ghostty_search_eligible, quote_url_for_prompt, render_visible_preview, sanitize_paste_text,
    validate_snapshot_bounds, validate_snapshot_envelope, CellSnapshot, CellWide, ColorRgb,
    CompressionScheduler, CompressionStep, CursorSnapshot, CursorState, CursorVisualStyle,
    DecodedTerminal, ImagePlacementSnapshot, IncrementalSnapshotDecoder, KeyAction, KeyCode,
    KeyEvent, KeyModifiers, MemoryUsage, MouseAction, MouseButton, MouseEvent, MousePosition,
    MouseRendererSize, NativeTerminal, NativeTerminalError, PasteContext, PasteDecision,
    PasteHazard, ProgramStatusEvent, ProgramStatusKind, ProgramStatusReport, ProgramStatusSink,
    ProgramStatusState, PromptKind, RenderSnapshot, ScrollViewport, ScrollbarState,
    SnapshotCodecOptions, TerminalEngine, TerminalImage, DEFAULT_MAX_SNAPSHOT_WIRE_BYTES,
    KITTY_GRAPHICS_IN_SNAPSHOT_SUPPORTED, LARGE_PASTE_BYTES, SNAPSHOT_MAGIC,
    SNAPSHOT_VERSION_CURRENT,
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
