//! Safe libghostty-vt terminal engine without any GPU or window dependency.
//!
//! All native resources are managed via Rust RAII (`Drop`), typed errors are returned, inputs are
//! validated at the Rust boundary, and foreign render state data is deterministically copied into
//! Rust owned data structures. The desktop's `native_terminal` module adds presentation on top.

pub mod bell;
mod cell_extractor;
pub mod color;
pub mod compression;
pub mod cursor;
pub mod engine;
pub mod error;
mod guards;
pub mod images;
pub mod key;
mod key_encoder;
mod lifecycle;
pub mod mouse;
mod mouse_encoder;
pub mod paste;
mod placeholders;
pub mod png_decoder;
mod program_status;
mod queries;
mod render_pass;
mod search;
mod selection;
pub mod snapshot;
pub mod snapshot_codec;
mod sys;
pub mod terminal;
pub mod thread_ownership;
mod url;
pub mod viewport;
mod vt_format;

pub use color::ColorRgb;
pub use compression::{CompressionScheduler, CompressionStep, MemoryUsage};
pub use cursor::{CursorSnapshot, CursorState, CursorVisualStyle};
pub use engine::TerminalEngine;
pub use error::NativeTerminalError;
pub use images::{ImagePlacementSnapshot, TerminalImage};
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
pub use search::ghostty_search_eligible;
pub use snapshot::{CellSnapshot, CellWide, RenderSnapshot};
pub use snapshot_codec::{
    decode_terminal_snapshot, encode_terminal_snapshot, encode_terminal_snapshot_buf,
    encode_terminal_snapshot_to_writer, validate_snapshot_bounds, validate_snapshot_envelope,
    DecodedTerminal, IncrementalSnapshotDecoder, SnapshotCodecOptions,
    DEFAULT_MAX_SNAPSHOT_WIRE_BYTES, KITTY_GRAPHICS_IN_SNAPSHOT_SUPPORTED, SNAPSHOT_MAGIC,
    SNAPSHOT_VERSION_CURRENT,
};
#[cfg(any(test, feature = "test-support"))]
pub use terminal::instances_created_on_this_thread;
pub use terminal::NativeTerminal;
pub use viewport::{ScrollViewport, ScrollbarState};
