//! Session identity and replay history shared by the terminal backend and the native terminal.

use serde::{Deserialize, Serialize};

/// Whether `id` names a session proxied from a paired host's daemon.
pub fn is_paired_session_id(id: &str) -> bool {
    id.starts_with("daemon-session:")
}

/// Ends a rebuilt history: an OSC no terminal acts on, so a viewer knows the older rows are all
/// in and can put its viewport back where the reader left it.
pub const HISTORY_REBUILT: &[u8] = b"\x1b]6973;ferryx-history\x1b\\";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HistorySegment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    pub bytes: Vec<u8>,
}
