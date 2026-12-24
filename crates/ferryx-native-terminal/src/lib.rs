//! The native terminal's renderer core: composition, input, scrolling, snapshots and the wgpu
//! renderer. `ferryx` re-exports each module at its old `native_terminal` path; the platform
//! views and the Tauri surface host stay there.

use ferryx_native_vt::{bell, color, cursor, engine, error, key, mouse, snapshot, terminal, viewport};
pub use ferryx_native_vt::{compression, paste, snapshot_codec, thread_ownership};

pub mod child_surface;
pub mod composition;
pub mod focus_gesture;
pub mod input;
pub mod renderer;
pub mod scroll;
pub mod snapshot_slot;
pub mod surface_error;
pub mod surface_shell;
pub mod surface_snapshot;
pub mod wheel;

pub use composition::{
    CellMetrics, CompositorTargetKind, LogicalBounds, PhysicalBounds, PlatformCompositorDescriptor,
    SurfaceCompositionLayout,
};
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
pub use input::NativeTerminalInput;
pub use renderer::{
    canonical_scenario, GlyphAtlasStats, NativeTerminalRenderer, OffscreenFrame, RendererConfig,
    SelectionSnapshot,
};
pub use scroll::{
    compute_attention_frame_rects, compute_scrollbar_overlay_rect, macos_wheel_scroll_rows,
    native_wheel_dispatch, NativeWheelDispatch, ScrollbarOverlayState, ATTENTION_FRAME_COLOR,
    ATTENTION_FRAME_THICKNESS_LOGICAL_PX, ATTENTION_HALO_COLOR,
};
pub use wheel::{compute_wheel_outcome, TerminalWheelOutcome};
#[cfg(any(test, feature = "test-support"))]
pub use ferryx_native_vt::instances_created_on_this_thread;
