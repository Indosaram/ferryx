//! Per-terminal parser and bounded store for the OSC 7502 Rich Block Protocol.
//!
//! Format: `ESC ] 7502 ; <json-or-kv> (ESC \ | BEL)`
//!
//! Supported declarative block kinds:
//! - `markdown`: safe Markdown prose (sanitized of raw `<script>`/`<iframe>`/`javascript:` URLs,
//!   bidi overrides, and control characters)
//! - `mermaid`: declarative Mermaid diagram source
//! - `table`: tabular columns and rows (plain text cells)
//! - `progress`: determinate (`0..=100`) or indeterminate progress bar with status
//! - `status_card`: structured status summary with key/value metadata fields
//!
//! Also supports clearing via `{"op":"clear"}` / `{"op":"clear","id":"..."}` or
//! `op=clear` / `op=clear:id=...`.
//!
//! Untrusted-input bounds:
//! - Raw OSC 7502 payload is strictly capped at [`MAX_OSC_SEQUENCE_BYTES`] (16 KiB); oversized
//!   sequences are dropped without unbounded buffering.
//! - At most [`MAX_BLOCKS_PER_SESSION`] (32) blocks are retained per session, evicting the least
//!   recently updated block when full.
//! - Every text field is stripped of C0/C1 control characters, Unicode Cf format/bidi overrides,
//!   dangerous raw HTML tags (`<script>`, `<iframe>`, `<style>`, `<object>`, `<embed>`), and
//!   executable URL schemes (`javascript:`, `vbscript:`, `data:text/html`).

use std::collections::HashMap;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Private-use OSC code for Ferryx's Safe Rich Block Protocol (beside OSC 7501 Program Status).
pub const OSC_RICH_BLOCK_CODE: u16 = 7502;
/// Hard cap on one OSC 7502 sequence payload in bytes (16 KiB).
pub const MAX_OSC_SEQUENCE_BYTES: usize = 16 * 1024;
/// Maximum number of retained rich blocks per terminal session (LRU eviction).
pub const MAX_BLOCKS_PER_SESSION: usize = 32;
/// Maximum UTF-8 bytes for a block `id`.
pub const MAX_BLOCK_ID_BYTES: usize = 128;
/// Maximum UTF-8 bytes for a block `title`.
pub const MAX_TITLE_BYTES: usize = 192;
/// Maximum UTF-8 bytes for `markdown.body` or `mermaid.diagram`.
pub const MAX_BODY_BYTES: usize = 12 * 1024;
/// Maximum number of columns in a `table` block.
pub const MAX_TABLE_COLUMNS: usize = 16;
/// Maximum number of rows in a `table` block.
pub const MAX_TABLE_ROWS: usize = 64;
/// Maximum UTF-8 bytes per table header or cell.
pub const MAX_TABLE_CELL_BYTES: usize = 512;
/// Maximum number of fields in a `status_card` block.
pub const MAX_STATUS_FIELDS: usize = 16;
/// Maximum UTF-8 bytes for a status field label or progress label.
pub const MAX_STATUS_LABEL_BYTES: usize = 96;
/// Maximum UTF-8 bytes for a status field value or summary.
pub const MAX_STATUS_VALUE_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RichProgressStatus {
    #[default]
    Running,
    Done,
    Error,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RichCardStatus {
    #[default]
    Info,
    Success,
    Warning,
    Error,
    Running,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RichStatusField {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RichBlockContent {
    Markdown {
        body: String,
    },
    Mermaid {
        diagram: String,
    },
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Progress {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default)]
        status: RichProgressStatus,
    },
    StatusCard {
        #[serde(default)]
        status: RichCardStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default)]
        fields: Vec<RichStatusField>,
    },
}

/// One sanitized, retained OSC 7502 rich block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RichBlock {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub updated_seq: u64,
    #[serde(flatten)]
    pub content: RichBlockContent,
}

/// Parsed, sanitized OSC 7502 event ready to apply to [`RichBlockStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RichBlockEvent {
    Upsert {
        id: Option<String>,
        title: Option<String>,
        content: RichBlockContent,
    },
    Clear {
        id: Option<String>,
    },
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RichBlockParseError {
    #[error("OSC 7502 payload exceeds {max_bytes} byte limit")]
    Oversized { max_bytes: usize },

    #[error("OSC 7502 payload is not valid UTF-8")]
    InvalidUtf8,

    #[error("OSC 7502 payload is empty")]
    Empty,

    #[error("OSC 7502 JSON payload is invalid: {0}")]
    InvalidJson(String),

    #[error("OSC 7502 payload has missing or unsupported block kind '{0}'")]
    UnsupportedKind(String),

    #[error("OSC 7502 payload has invalid field '{field}': {reason}")]
    InvalidField { field: String, reason: String },
}

#[derive(Debug, Default)]
enum OscScanState {
    #[default]
    Ground,
    Escape,
    OscCode,
    Payload,
    PayloadEscape,
    OtherString,
    OtherEscape,
}

/// Incremental, bounded byte-stream scanner for `ESC ] 7502 ; <payload> (ESC \ | BEL)`.
///
/// Mirrors [`crate::screen_mirror`]'s `MirrorTitle` scanner: plain output skips straight to the
/// next `ESC` via `memchr`, chunk splits anywhere (including inside `7502;` or between `ESC` and
/// `\`) are handled cleanly, and any sequence over [`MAX_OSC_SEQUENCE_BYTES`] is drained and
/// dropped without growing the buffer.
#[derive(Debug, Default)]
pub struct Osc7502Scanner {
    state: OscScanState,
    code_buf: [u8; 8],
    code_len: usize,
    payload: Vec<u8>,
    overflowed: bool,
    dropped_oversized: u64,
}

impl Osc7502Scanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.state = OscScanState::Ground;
        self.code_len = 0;
        self.payload.clear();
        self.overflowed = false;
    }

    pub fn dropped_oversized(&self) -> u64 {
        self.dropped_oversized
    }

    /// Feeds raw terminal bytes and invokes `on_payload` for each completed, within-bounds
    /// OSC 7502 payload.
    pub fn feed<F>(&mut self, bytes: &[u8], mut on_payload: F)
    where
        F: FnMut(&[u8]),
    {
        let mut index = 0;
        while index < bytes.len() {
            if matches!(self.state, OscScanState::Ground) {
                match memchr::memchr(0x1b, &bytes[index..]) {
                    Some(offset) => index += offset,
                    None => break,
                }
            }
            let byte = bytes[index];
            index += 1;

            // CAN (0x18) and SUB (0x1a) abort any active control string per ECMA-48.
            if byte == 0x18 || byte == 0x1a {
                self.payload.clear();
                self.code_len = 0;
                self.overflowed = false;
                self.state = OscScanState::Ground;
                continue;
            }

            match self.state {
                OscScanState::Ground => {
                    if byte == 0x1b {
                        self.state = OscScanState::Escape;
                    }
                }
                OscScanState::Escape => match byte {
                    b']' => {
                        self.code_len = 0;
                        self.state = OscScanState::OscCode;
                    }
                    b'P' | b'X' | b'^' | b'_' => {
                        self.state = OscScanState::OtherString;
                    }
                    0x1b => {
                        self.state = OscScanState::Escape;
                    }
                    _ => {
                        self.state = OscScanState::Ground;
                    }
                },
                OscScanState::OscCode => match byte {
                    b'0'..=b'9' => {
                        if self.code_len < self.code_buf.len() {
                            self.code_buf[self.code_len] = byte;
                            self.code_len += 1;
                        } else {
                            self.state = OscScanState::OtherString;
                        }
                    }
                    b';' => {
                        if &self.code_buf[..self.code_len] == b"7502" {
                            self.payload.clear();
                            self.overflowed = false;
                            self.state = OscScanState::Payload;
                        } else {
                            self.state = OscScanState::OtherString;
                        }
                    }
                    0x07 => {
                        self.state = OscScanState::Ground;
                    }
                    0x1b => {
                        self.state = OscScanState::OtherEscape;
                    }
                    _ => {
                        self.state = OscScanState::OtherString;
                    }
                },
                OscScanState::Payload => match byte {
                    0x07 => {
                        self.finish_payload(&mut on_payload);
                        self.state = OscScanState::Ground;
                    }
                    0x1b => {
                        self.state = OscScanState::PayloadEscape;
                    }
                    _ => {
                        if !self.overflowed {
                            if self.payload.len() < MAX_OSC_SEQUENCE_BYTES {
                                self.payload.push(byte);
                            } else {
                                self.overflowed = true;
                                self.payload.clear();
                            }
                        }
                    }
                },
                OscScanState::PayloadEscape => match byte {
                    b'\\' => {
                        self.finish_payload(&mut on_payload);
                        self.state = OscScanState::Ground;
                    }
                    b']' => {
                        // Previous OSC was abandoned without ST; start the new OSC cleanly.
                        self.payload.clear();
                        self.overflowed = false;
                        self.code_len = 0;
                        self.state = OscScanState::OscCode;
                    }
                    0x1b => {
                        self.payload.clear();
                        self.overflowed = false;
                        self.state = OscScanState::Escape;
                    }
                    _ => {
                        self.payload.clear();
                        self.overflowed = false;
                        self.state = OscScanState::Ground;
                    }
                },
                OscScanState::OtherString => match byte {
                    0x07 => self.state = OscScanState::Ground,
                    0x1b => self.state = OscScanState::OtherEscape,
                    _ => {}
                },
                OscScanState::OtherEscape => match byte {
                    b'\\' => self.state = OscScanState::Ground,
                    b']' => {
                        self.code_len = 0;
                        self.state = OscScanState::OscCode;
                    }
                    0x1b => self.state = OscScanState::Escape,
                    _ => self.state = OscScanState::Ground,
                },
            }
        }
    }

    fn finish_payload<F>(&mut self, on_payload: &mut F)
    where
        F: FnMut(&[u8]),
    {
        if self.overflowed {
            self.dropped_oversized = self.dropped_oversized.saturating_add(1);
            self.overflowed = false;
            self.payload.clear();
            return;
        }
        if !self.payload.is_empty() {
            on_payload(&self.payload);
        }
        self.payload.clear();
    }
}

/// Bounded per-session store of OSC 7502 rich blocks with LRU eviction.
#[derive(Debug, Default)]
pub struct RichBlockStore {
    scanner: Osc7502Scanner,
    blocks: HashMap<String, RichBlock>,
    clock: u64,
    auto_id_seq: u64,
    revision: u64,
    dropped_malformed: u64,
}

impl RichBlockStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scans raw terminal output bytes for OSC 7502 sequences and applies every valid event.
    /// Returns the number of valid events applied.
    pub fn feed_bytes(&mut self, bytes: &[u8]) -> usize {
        let mut completed: Vec<Vec<u8>> = Vec::new();
        self.scanner.feed(bytes, |payload| {
            completed.push(payload.to_vec());
        });

        let mut applied = 0;
        for raw in completed {
            match parse_rich_block_payload(&raw) {
                Ok(event) => {
                    if self.apply(event) {
                        applied += 1;
                    }
                }
                Err(_) => {
                    self.dropped_malformed = self.dropped_malformed.saturating_add(1);
                }
            }
        }
        applied
    }

    /// Applies one parsed [`RichBlockEvent`], enforcing the [`MAX_BLOCKS_PER_SESSION`] LRU cap.
    /// Returns `true` when the store state changed.
    pub fn apply(&mut self, event: RichBlockEvent) -> bool {
        match event {
            RichBlockEvent::Clear { id } => {
                let changed = match id.as_deref() {
                    None | Some("") => {
                        let had_any = !self.blocks.is_empty();
                        self.blocks.clear();
                        had_any
                    }
                    Some(target) => self.blocks.remove(target).is_some(),
                };
                if changed {
                    self.revision = self.revision.saturating_add(1);
                }
                changed
            }
            RichBlockEvent::Upsert { id, title, content } => {
                let resolved_id = match id.filter(|s| !s.is_empty()) {
                    Some(explicit) => explicit,
                    None => {
                        self.auto_id_seq = self.auto_id_seq.saturating_add(1);
                        format!("block-{}", self.auto_id_seq)
                    }
                };
                if !self.blocks.contains_key(&resolved_id)
                    && self.blocks.len() >= MAX_BLOCKS_PER_SESSION
                {
                    self.evict_lru();
                }
                self.clock = self.clock.saturating_add(1);
                self.revision = self.revision.saturating_add(1);
                let block = RichBlock {
                    id: resolved_id.clone(),
                    title,
                    updated_seq: self.clock,
                    content,
                };
                self.blocks.insert(resolved_id, block);
                true
            }
        }
    }

    /// Returns all retained blocks ordered from least recently updated to most recently updated.
    pub fn blocks(&self) -> Vec<RichBlock> {
        let mut out: Vec<RichBlock> = self.blocks.values().cloned().collect();
        out.sort_by_key(|block| block.updated_seq);
        out
    }

    pub fn get(&self, id: &str) -> Option<&RichBlock> {
        self.blocks.get(id)
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn dropped_oversized(&self) -> u64 {
        self.scanner.dropped_oversized()
    }

    pub fn dropped_malformed(&self) -> u64 {
        self.dropped_malformed
    }

    pub fn clear(&mut self) {
        if !self.blocks.is_empty() {
            self.blocks.clear();
            self.revision = self.revision.saturating_add(1);
        }
    }

    pub fn reset(&mut self) {
        self.scanner.reset();
        self.clear();
    }

    fn evict_lru(&mut self) {
        let oldest = self
            .blocks
            .iter()
            .min_by_key(|(_, block)| block.updated_seq)
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            self.blocks.remove(&id);
        }
    }
}

/// Parses one complete OSC 7502 payload (either JSON object or `:`-delimited `key=value` pairs)
/// and sanitizes all fields.
pub fn parse_rich_block_payload(payload: &[u8]) -> Result<RichBlockEvent, RichBlockParseError> {
    if payload.len() > MAX_OSC_SEQUENCE_BYTES {
        return Err(RichBlockParseError::Oversized {
            max_bytes: MAX_OSC_SEQUENCE_BYTES,
        });
    }
    let text = std::str::from_utf8(payload).map_err(|_| RichBlockParseError::InvalidUtf8)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(RichBlockParseError::Empty);
    }
    if trimmed.starts_with('{') {
        parse_json_payload(trimmed)
    } else {
        parse_kv_payload(trimmed)
    }
}

fn parse_json_payload(text: &str) -> Result<RichBlockEvent, RichBlockParseError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|err| RichBlockParseError::InvalidJson(err.to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| RichBlockParseError::InvalidJson("expected JSON object".into()))?;

    let id = optional_str(obj, "id")
        .map(|s| sanitize_single_line(s, MAX_BLOCK_ID_BYTES))
        .filter(|s| !s.is_empty());

    let op = optional_str(obj, "op")
        .or_else(|| optional_str(obj, "action"))
        .map(str::to_ascii_lowercase);
    let kind_raw = optional_str(obj, "kind")
        .or_else(|| optional_str(obj, "type"))
        .map(str::to_ascii_lowercase);

    if op.as_deref() == Some("clear") || kind_raw.as_deref() == Some("clear") {
        return Ok(RichBlockEvent::Clear { id });
    }

    let kind = kind_raw.ok_or_else(|| RichBlockParseError::UnsupportedKind(String::new()))?;
    let title = optional_str(obj, "title")
        .map(|s| sanitize_single_line(s, MAX_TITLE_BYTES))
        .filter(|s| !s.is_empty());

    let content = match kind.as_str() {
        "markdown" => {
            let raw_body = optional_str(obj, "body")
                .or_else(|| optional_str(obj, "content"))
                .or_else(|| optional_str(obj, "markdown"))
                .ok_or_else(|| RichBlockParseError::InvalidField {
                    field: "body".into(),
                    reason: "markdown block requires a string body".into(),
                })?;
            let body = sanitize_multiline(raw_body, MAX_BODY_BYTES);
            RichBlockContent::Markdown { body }
        }
        "mermaid" => {
            let raw_diagram = optional_str(obj, "diagram")
                .or_else(|| optional_str(obj, "code"))
                .or_else(|| optional_str(obj, "body"))
                .ok_or_else(|| RichBlockParseError::InvalidField {
                    field: "diagram".into(),
                    reason: "mermaid block requires a string diagram".into(),
                })?;
            let diagram = sanitize_multiline(raw_diagram, MAX_BODY_BYTES);
            if diagram.trim().is_empty() {
                return Err(RichBlockParseError::InvalidField {
                    field: "diagram".into(),
                    reason: "mermaid diagram cannot be empty".into(),
                });
            }
            RichBlockContent::Mermaid { diagram }
        }
        "table" => {
            let columns = obj
                .get("columns")
                .or_else(|| obj.get("headers"))
                .and_then(Value::as_array)
                .ok_or_else(|| RichBlockParseError::InvalidField {
                    field: "columns".into(),
                    reason: "table block requires a columns array".into(),
                })?
                .iter()
                .take(MAX_TABLE_COLUMNS)
                .map(|cell| sanitize_single_line(&value_to_cell_string(cell), MAX_TABLE_CELL_BYTES))
                .collect::<Vec<_>>();
            if columns.is_empty() {
                return Err(RichBlockParseError::InvalidField {
                    field: "columns".into(),
                    reason: "table block requires at least one column".into(),
                });
            }
            let rows = obj
                .get("rows")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .take(MAX_TABLE_ROWS)
                        .filter_map(Value::as_array)
                        .map(|row| {
                            row.iter()
                                .take(columns.len())
                                .map(|cell| {
                                    sanitize_single_line(
                                        &value_to_cell_string(cell),
                                        MAX_TABLE_CELL_BYTES,
                                    )
                                })
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            RichBlockContent::Table { columns, rows }
        }
        "progress" => {
            let value = parse_progress_value(obj.get("value").or_else(|| obj.get("percent")));
            let label = optional_str(obj, "label")
                .or_else(|| optional_str(obj, "message"))
                .map(|s| sanitize_single_line(s, MAX_STATUS_LABEL_BYTES))
                .filter(|s| !s.is_empty());
            let status = optional_str(obj, "status")
                .map(parse_progress_status)
                .transpose()?
                .unwrap_or_default();
            RichBlockContent::Progress {
                value,
                label,
                status,
            }
        }
        "status_card" | "statuscard" => {
            let status = optional_str(obj, "status")
                .map(parse_card_status)
                .transpose()?
                .unwrap_or_default();
            let summary = optional_str(obj, "summary")
                .or_else(|| optional_str(obj, "message"))
                .or_else(|| optional_str(obj, "msg"))
                .map(|s| sanitize_single_line(s, MAX_STATUS_VALUE_BYTES))
                .filter(|s| !s.is_empty());
            let fields = obj
                .get("fields")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .take(MAX_STATUS_FIELDS)
                        .filter_map(|item| {
                            let map = item.as_object()?;
                            let label = sanitize_single_line(
                                optional_str(map, "label").or_else(|| optional_str(map, "key"))?,
                                MAX_STATUS_LABEL_BYTES,
                            );
                            if label.is_empty() {
                                return None;
                            }
                            let val_raw = map
                                .get("value")
                                .map(value_to_cell_string)
                                .unwrap_or_default();
                            let value = sanitize_single_line(&val_raw, MAX_STATUS_VALUE_BYTES);
                            Some(RichStatusField { label, value })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            RichBlockContent::StatusCard {
                status,
                summary,
                fields,
            }
        }
        other => return Err(RichBlockParseError::UnsupportedKind(other.to_string())),
    };

    Ok(RichBlockEvent::Upsert { id, title, content })
}

fn parse_kv_payload(text: &str) -> Result<RichBlockEvent, RichBlockParseError> {
    let mut pairs: HashMap<String, String> = HashMap::new();
    for entry in text.split(':') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((key, val)) = entry.split_once('=') else {
            return Err(RichBlockParseError::InvalidField {
                field: entry.to_string(),
                reason: "expected key=value pair".into(),
            });
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        pairs.insert(key, val.to_string());
    }

    let id = pairs
        .get("id")
        .map(|s| sanitize_single_line(s, MAX_BLOCK_ID_BYTES))
        .filter(|s| !s.is_empty());

    if pairs.get("op").map(|s| s.eq_ignore_ascii_case("clear")) == Some(true)
        || pairs.get("kind").map(|s| s.eq_ignore_ascii_case("clear")) == Some(true)
        || pairs
            .get("clear")
            .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
            == Some(true)
    {
        return Ok(RichBlockEvent::Clear { id });
    }

    let kind = pairs
        .get("kind")
        .or_else(|| pairs.get("type"))
        .map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| RichBlockParseError::UnsupportedKind(String::new()))?;

    let title = kv_text(&pairs, "title", "title_b64")?
        .map(|s| sanitize_single_line(&s, MAX_TITLE_BYTES))
        .filter(|s| !s.is_empty());

    let content = match kind.as_str() {
        "markdown" => {
            let raw_body = kv_text(&pairs, "body", "body_b64")?
                .or(kv_text(&pairs, "content", "content_b64")?)
                .ok_or_else(|| RichBlockParseError::InvalidField {
                    field: "body".into(),
                    reason: "markdown block requires body or body_b64".into(),
                })?;
            RichBlockContent::Markdown {
                body: sanitize_multiline(&raw_body, MAX_BODY_BYTES),
            }
        }
        "mermaid" => {
            let raw_diagram = kv_text(&pairs, "diagram", "diagram_b64")?
                .or(kv_text(&pairs, "code", "code_b64")?)
                .or(kv_text(&pairs, "body", "body_b64")?)
                .ok_or_else(|| RichBlockParseError::InvalidField {
                    field: "diagram".into(),
                    reason: "mermaid block requires diagram or diagram_b64".into(),
                })?;
            let diagram = sanitize_multiline(&raw_diagram, MAX_BODY_BYTES);
            if diagram.trim().is_empty() {
                return Err(RichBlockParseError::InvalidField {
                    field: "diagram".into(),
                    reason: "mermaid diagram cannot be empty".into(),
                });
            }
            RichBlockContent::Mermaid { diagram }
        }
        "table" => {
            let raw_cols = kv_text(&pairs, "columns", "columns_b64")?.ok_or_else(|| {
                RichBlockParseError::InvalidField {
                    field: "columns".into(),
                    reason: "table block requires columns".into(),
                }
            })?;
            let columns: Vec<String> = raw_cols
                .split(',')
                .take(MAX_TABLE_COLUMNS)
                .map(|c| sanitize_single_line(c, MAX_TABLE_CELL_BYTES))
                .filter(|c| !c.is_empty())
                .collect();
            if columns.is_empty() {
                return Err(RichBlockParseError::InvalidField {
                    field: "columns".into(),
                    reason: "table block requires at least one column".into(),
                });
            }
            let rows = match kv_text(&pairs, "rows", "rows_b64")? {
                Some(raw_rows) if !raw_rows.trim().is_empty() => raw_rows
                    .split('|')
                    .take(MAX_TABLE_ROWS)
                    .map(|row| {
                        row.split(',')
                            .take(columns.len())
                            .map(|cell| sanitize_single_line(cell, MAX_TABLE_CELL_BYTES))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            RichBlockContent::Table { columns, rows }
        }
        "progress" => {
            let value = pairs
                .get("value")
                .or_else(|| pairs.get("percent"))
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|&v| (0..=100).contains(&v))
                .and_then(|v| u8::try_from(v).ok());
            let label = kv_text(&pairs, "label", "label_b64")?
                .or(kv_text(&pairs, "msg", "msg_b64")?)
                .map(|s| sanitize_single_line(&s, MAX_STATUS_LABEL_BYTES))
                .filter(|s| !s.is_empty());
            let status = pairs
                .get("status")
                .map(|s| parse_progress_status(s))
                .transpose()?
                .unwrap_or_default();
            RichBlockContent::Progress {
                value,
                label,
                status,
            }
        }
        "status_card" | "statuscard" => {
            let status = pairs
                .get("status")
                .map(|s| parse_card_status(s))
                .transpose()?
                .unwrap_or_default();
            let summary = kv_text(&pairs, "summary", "summary_b64")?
                .or(kv_text(&pairs, "message", "message_b64")?)
                .or(kv_text(&pairs, "msg", "msg_b64")?)
                .map(|s| sanitize_single_line(&s, MAX_STATUS_VALUE_BYTES))
                .filter(|s| !s.is_empty());
            let fields = match kv_text(&pairs, "fields", "fields_b64")? {
                Some(raw_fields) if !raw_fields.trim().is_empty() => raw_fields
                    .split(',')
                    .take(MAX_STATUS_FIELDS)
                    .filter_map(|item| {
                        let (k, v) = item.split_once('=')?;
                        let label = sanitize_single_line(k, MAX_STATUS_LABEL_BYTES);
                        if label.is_empty() {
                            return None;
                        }
                        let value = sanitize_single_line(v, MAX_STATUS_VALUE_BYTES);
                        Some(RichStatusField { label, value })
                    })
                    .collect(),
                _ => Vec::new(),
            };
            RichBlockContent::StatusCard {
                status,
                summary,
                fields,
            }
        }
        other => return Err(RichBlockParseError::UnsupportedKind(other.to_string())),
    };

    Ok(RichBlockEvent::Upsert { id, title, content })
}

fn kv_text(
    pairs: &HashMap<String, String>,
    plain_key: &str,
    b64_key: &str,
) -> Result<Option<String>, RichBlockParseError> {
    if let Some(encoded) = pairs.get(b64_key) {
        let decoded = BASE64_STANDARD.decode(encoded.as_bytes()).map_err(|_| {
            RichBlockParseError::InvalidField {
                field: b64_key.to_string(),
                reason: "invalid base64".into(),
            }
        })?;
        if decoded.len() > MAX_OSC_SEQUENCE_BYTES {
            return Err(RichBlockParseError::Oversized {
                max_bytes: MAX_OSC_SEQUENCE_BYTES,
            });
        }
        let text = String::from_utf8(decoded).map_err(|_| RichBlockParseError::InvalidUtf8)?;
        return Ok(Some(text));
    }
    Ok(pairs.get(plain_key).cloned())
}

fn optional_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn value_to_cell_string(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn parse_progress_value(val: Option<&Value>) -> Option<u8> {
    let raw = val?;
    if raw.is_null() {
        return None;
    }
    if let Some(n) = raw.as_i64() {
        return u8::try_from(n).ok().filter(|&v| v <= 100);
    }
    if let Some(f) = raw.as_f64() {
        if f.is_finite() && (0.0..=100.0).contains(&f) {
            return Some(f.round() as u8);
        }
    }
    None
}

fn parse_progress_status(raw: &str) -> Result<RichProgressStatus, RichBlockParseError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" | "working" | "in_progress" => Ok(RichProgressStatus::Running),
        "done" | "complete" | "completed" | "success" => Ok(RichProgressStatus::Done),
        "error" | "failed" => Ok(RichProgressStatus::Error),
        "paused" | "blocked" => Ok(RichProgressStatus::Paused),
        other => Err(RichBlockParseError::InvalidField {
            field: "status".into(),
            reason: format!("unsupported progress status '{other}'"),
        }),
    }
}

fn parse_card_status(raw: &str) -> Result<RichCardStatus, RichBlockParseError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "info" | "neutral" => Ok(RichCardStatus::Info),
        "success" | "ok" | "done" => Ok(RichCardStatus::Success),
        "warning" | "warn" => Ok(RichCardStatus::Warning),
        "error" | "failed" | "danger" => Ok(RichCardStatus::Error),
        "running" | "working" => Ok(RichCardStatus::Running),
        other => Err(RichBlockParseError::InvalidField {
            field: "status".into(),
            reason: format!("unsupported status_card status '{other}'"),
        }),
    }
}

/// Strips all C0/C1 control characters, Unicode Cf/bidi overrides, dangerous raw HTML tags,
/// and executable URL schemes, then caps to `max_bytes` on a UTF-8 char boundary.
pub fn sanitize_single_line(text: &str, max_bytes: usize) -> String {
    let stripped: String = text
        .chars()
        .filter(|ch| !ch.is_control() && !is_format_char(*ch))
        .collect();
    let safe_html = strip_dangerous_html(&stripped);
    let safe_urls = neutralize_dangerous_urls(&safe_html);
    truncate_utf8(safe_urls.trim(), max_bytes)
}

/// Sanitizes multiline text (Markdown / Mermaid): normalizes CRLF/CR to LF, preserves `\n` and
/// `\t`, strips all other C0/C1 control chars and Unicode Cf/bidi overrides, strips dangerous
/// raw HTML tags and executable URL schemes, and truncates to `max_bytes` on a UTF-8 boundary.
pub fn sanitize_multiline(text: &str, max_bytes: usize) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
            continue;
        }
        if (ch == '\n' || ch == '\t' || !ch.is_control()) && !is_format_char(ch) {
            normalized.push(ch);
        }
    }
    let safe_html = strip_dangerous_html(&normalized);
    let safe_urls = neutralize_dangerous_urls(&safe_html);
    truncate_utf8(&safe_urls, max_bytes)
}

const PAIRED_DANGEROUS_TAGS: &[&str] = &["script", "style", "iframe", "object", "noscript"];
const VOID_DANGEROUS_TAGS: &[&str] = &["embed", "applet", "base", "meta", "link", "form"];

/// Strips dangerous raw HTML blocks (`<script>...</script>`, `<style>...</style>`,
/// `<iframe>...</iframe>`, `<object>...</object>`, `<embed ...>`, etc.), case-insensitively and
/// without regex backtracking. Unclosed dangerous paired tags strip through end-of-input.
pub fn strip_dangerous_html(input: &str) -> String {
    let mut current = input.to_string();
    // Pass 1: collapse paired dangerous elements to a fixed point first so nested evasions like
    // `<scr<script></script>ipt>pwn</script>after` preserve `after` while stripping `pwn`.
    for _ in 0..4 {
        let next = strip_dangerous_html_once(&current, false);
        if next == current {
            break;
        }
        current = next;
    }
    // Pass 2: strip any remaining stray closing tags or unclosed/void dangerous tags.
    for _ in 0..4 {
        let next = strip_dangerous_html_once(&current, true);
        if next == current {
            break;
        }
        current = next;
    }
    current
}

fn strip_dangerous_html_once(input: &str, strip_stray_closers: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let Some(rel_lt) = memchr::memchr(b'<', &bytes[i..]) else {
            out.push_str(&input[i..]);
            break;
        };
        let lt = i + rel_lt;
        out.push_str(&input[i..lt]);

        if let Some((tag_name, is_closing, tag_end)) = parse_html_tag_head(&input[lt..]) {
            let abs_tag_end = lt + tag_end;
            let lower = tag_name.to_ascii_lowercase();
            if PAIRED_DANGEROUS_TAGS.contains(&lower.as_str()) {
                if is_closing {
                    if strip_stray_closers {
                        i = abs_tag_end;
                        continue;
                    }
                } else {
                    // Consume through the matching closing tag, or end of string if unclosed.
                    if let Some(close_end) = find_closing_tag(&input[abs_tag_end..], &lower) {
                        i = abs_tag_end + close_end;
                    } else {
                        i = bytes.len();
                    }
                    continue;
                }
            }
            if VOID_DANGEROUS_TAGS.contains(&lower.as_str()) {
                i = abs_tag_end;
                continue;
            }
        }

        // Keep ordinary `<` (e.g. `a < b` or Mermaid `A --> B` or harmless markdown text).
        out.push('<');
        i = lt + 1;
    }
    out
}

/// Parses `<tag ...>` or `</tag ...>` at the start of `s`, returning `(tag_name, is_closing,
/// byte_offset_after_gt)`.
fn parse_html_tag_head(s: &str) -> Option<(&str, bool, usize)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    let mut idx = 1;
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    let is_closing = if bytes.get(idx) == Some(&b'/') {
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        true
    } else {
        false
    };
    let name_start = idx;
    while idx < bytes.len() && bytes[idx].is_ascii_alphabetic() {
        idx += 1;
    }
    if idx == name_start {
        return None;
    }
    let tag_name = &s[name_start..idx];
    // Tag name must be followed by whitespace, `/`, `>`, or end of string.
    if let Some(&next) = bytes.get(idx) {
        if !next.is_ascii_whitespace() && next != b'>' && next != b'/' {
            return None;
        }
    }
    // Scan forward to `>` respecting quoted attributes.
    let mut quote: Option<u8> = None;
    while idx < bytes.len() {
        let b = bytes[idx];
        idx += 1;
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some((tag_name, is_closing, idx)),
            None => {}
        }
    }
    // Unterminated dangerous opening tag (e.g. `<script src=...`): treat as running to end.
    Some((tag_name, is_closing, bytes.len()))
}

fn find_closing_tag(haystack: &str, lower_tag: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rel = memchr::memchr(b'<', &bytes[i..])?;
        let lt = i + rel;
        if let Some((name, true, end)) = parse_html_tag_head(&haystack[lt..]) {
            if name.eq_ignore_ascii_case(lower_tag) {
                return Some(lt + end);
            }
        }
        i = lt + 1;
    }
    None
}

const DANGEROUS_URL_PREFIXES: &[&[u8]] = &[b"javascript:", b"vbscript:", b"data:text/html"];

/// Neutralizes `javascript:`, `vbscript:`, and `data:text/html` URL schemes case-insensitively,
/// including obfuscations with embedded ASCII whitespace/tabs/newlines (e.g. `java\tscript:`)
/// and nested evasions (`jajavascript:vascript:`).
pub fn neutralize_dangerous_urls(input: &str) -> String {
    let mut current = input.to_string();
    for _ in 0..4 {
        let next = neutralize_dangerous_urls_once(&current);
        if next == current {
            break;
        }
        current = next;
    }
    current
}

fn neutralize_dangerous_urls_once(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if let Some(span_len) = match_dangerous_url_prefix(&bytes[i..]) {
            i += span_len;
            continue;
        }
        let ch = input[i..].chars().next().expect("valid UTF-8 char");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Checks if `slice` starts with a dangerous scheme (allowing ASCII whitespace inside the scheme
/// letters because browsers strip tabs/newlines inside URLs). Returns the matched byte span.
fn match_dangerous_url_prefix(slice: &[u8]) -> Option<usize> {
    let first = *slice.first()?;
    let first_lower = first.to_ascii_lowercase();
    if !matches!(first_lower, b'j' | b'v' | b'd') {
        return None;
    }
    for &target in DANGEROUS_URL_PREFIXES {
        if first_lower != target[0] {
            continue;
        }
        let mut s_idx = 0;
        let mut t_idx = 0;
        while t_idx < target.len() && s_idx < slice.len() {
            let b = slice[s_idx];
            if t_idx > 0 && b.is_ascii_whitespace() {
                s_idx += 1;
                continue;
            }
            if b.to_ascii_lowercase() == target[t_idx] {
                s_idx += 1;
                t_idx += 1;
            } else {
                break;
            }
        }
        if t_idx == target.len() {
            return Some(s_idx);
        }
    }
    None
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Unicode general category Cf (format characters): bidi controls, zero-width characters, BOM,
/// interlinear annotation marks, tag characters, and similar invisible formatting.
fn is_format_char(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn osc_st(payload: &str) -> Vec<u8> {
        format!("\x1b]7502;{payload}\x1b\\").into_bytes()
    }

    fn osc_bel(payload: &str) -> Vec<u8> {
        format!("\x1b]7502;{payload}\x07").into_bytes()
    }

    #[test]
    fn parses_all_five_declarative_block_kinds_from_json() {
        let mut store = RichBlockStore::new();

        let md = osc_st(
            r#"{"id":"md1","kind":"markdown","title":"Notes","body":"**Hello** world\n\n- item"}"#,
        );
        let mermaid = osc_st(
            r#"{"id":"mm1","kind":"mermaid","title":"Pipeline","diagram":"graph TD\nA-->B"}"#,
        );
        let table = osc_st(
            r#"{"id":"tb1","kind":"table","title":"Bench","columns":["Suite","Ms"],"rows":[["core",12],["ui",34]]}"#,
        );
        let progress = osc_st(
            r#"{"id":"pr1","kind":"progress","title":"Build","value":65,"label":"Linking","status":"running"}"#,
        );
        let card = osc_st(
            r#"{"id":"sc1","kind":"status_card","title":"Deploy","status":"success","summary":"Shipped","fields":[{"label":"Env","value":"prod"}]}"#,
        );

        assert_eq!(store.feed_bytes(&md), 1);
        assert_eq!(store.feed_bytes(&mermaid), 1);
        assert_eq!(store.feed_bytes(&table), 1);
        assert_eq!(store.feed_bytes(&progress), 1);
        assert_eq!(store.feed_bytes(&card), 1);

        assert_eq!(store.len(), 5);
        assert_eq!(
            store.get("md1").unwrap().content,
            RichBlockContent::Markdown {
                body: "**Hello** world\n\n- item".into()
            }
        );
        assert_eq!(
            store.get("mm1").unwrap().content,
            RichBlockContent::Mermaid {
                diagram: "graph TD\nA-->B".into()
            }
        );
        assert_eq!(
            store.get("tb1").unwrap().content,
            RichBlockContent::Table {
                columns: vec!["Suite".into(), "Ms".into()],
                rows: vec![
                    vec!["core".into(), "12".into()],
                    vec!["ui".into(), "34".into()]
                ]
            }
        );
        assert_eq!(
            store.get("pr1").unwrap().content,
            RichBlockContent::Progress {
                value: Some(65),
                label: Some("Linking".into()),
                status: RichProgressStatus::Running
            }
        );
        assert_eq!(
            store.get("sc1").unwrap().content,
            RichBlockContent::StatusCard {
                status: RichCardStatus::Success,
                summary: Some("Shipped".into()),
                fields: vec![RichStatusField {
                    label: "Env".into(),
                    value: "prod".into()
                }]
            }
        );
    }

    #[test]
    fn parses_kv_payloads_including_base64_and_bel_terminator() {
        let mut store = RichBlockStore::new();
        let body_b64 = BASE64_STANDARD.encode("# Title\n\nBody with : colons");
        let seq = osc_bel(&format!(
            "id=kv-md:kind=markdown:title=Report:body_b64={body_b64}"
        ));
        assert_eq!(store.feed_bytes(&seq), 1);
        let block = store.get("kv-md").unwrap();
        assert_eq!(block.title.as_deref(), Some("Report"));
        assert_eq!(
            block.content,
            RichBlockContent::Markdown {
                body: "# Title\n\nBody with : colons".into()
            }
        );

        let prog = osc_st("id=kv-p:kind=progress:value=100:label=Done:status=done");
        assert_eq!(store.feed_bytes(&prog), 1);
        assert_eq!(
            store.get("kv-p").unwrap().content,
            RichBlockContent::Progress {
                value: Some(100),
                label: Some("Done".into()),
                status: RichProgressStatus::Done
            }
        );

        let tbl = osc_st("id=kv-t:kind=table:columns=Name,Pass:rows=a,yes|b,no");
        assert_eq!(store.feed_bytes(&tbl), 1);
        assert_eq!(
            store.get("kv-t").unwrap().content,
            RichBlockContent::Table {
                columns: vec!["Name".into(), "Pass".into()],
                rows: vec![
                    vec!["a".into(), "yes".into()],
                    vec!["b".into(), "no".into()]
                ]
            }
        );
    }

    #[test]
    fn handles_chunk_splits_and_ignores_unrelated_osc_sequences() {
        let mut store = RichBlockStore::new();
        let stream = b"normal output \x1b]0;Window Title\x07\x1b]7501;state=working\x1b\\\x1b]7502;{\"id\":\"split\",\"kind\":\"progress\",\"value\":50}\x1b\\trailing";
        // Feed 1 byte at a time to exercise every scanner state transition across chunk splits.
        let mut total = 0;
        for byte in stream {
            total += store.feed_bytes(std::slice::from_ref(byte));
        }
        assert_eq!(total, 1);
        assert_eq!(store.len(), 1);
        assert!(store.get("split").is_some());
    }

    #[test]
    fn enforces_max_sequence_size_16kib_and_drops_oversized() {
        let mut store = RichBlockStore::new();
        let huge_body = "x".repeat(MAX_OSC_SEQUENCE_BYTES + 128);
        let oversized = osc_st(&format!(
            r#"{{"id":"huge","kind":"markdown","body":"{huge_body}"}}"#
        ));
        assert_eq!(store.feed_bytes(&oversized), 0);
        assert_eq!(store.dropped_oversized(), 1);
        assert!(store.is_empty());

        // Subsequent valid sequence still parses cleanly after oversized drop.
        let ok = osc_st(r#"{"id":"after","kind":"progress","value":10}"#);
        assert_eq!(store.feed_bytes(&ok), 1);
        assert!(store.get("after").is_some());
    }

    #[test]
    fn enforces_32_block_lru_eviction() {
        let mut store = RichBlockStore::new();
        for idx in 0..MAX_BLOCKS_PER_SESSION {
            let seq = osc_st(&format!(
                r#"{{"id":"b{idx}","kind":"progress","value":{}}}"#,
                idx % 100
            ));
            assert_eq!(store.feed_bytes(&seq), 1);
        }
        assert_eq!(store.len(), MAX_BLOCKS_PER_SESSION);

        // Touch b0 so b1 becomes least recently updated.
        let touch_b0 = osc_st(r#"{"id":"b0","kind":"progress","value":99}"#);
        assert_eq!(store.feed_bytes(&touch_b0), 1);
        assert_eq!(store.len(), MAX_BLOCKS_PER_SESSION);

        // Inserting a 33rd unique id evicts b1, preserving b0 and b32.
        let insert_new = osc_st(r#"{"id":"b32","kind":"progress","value":1}"#);
        assert_eq!(store.feed_bytes(&insert_new), 1);
        assert_eq!(store.len(), MAX_BLOCKS_PER_SESSION);
        assert!(store.get("b1").is_none());
        assert!(store.get("b0").is_some());
        assert!(store.get("b32").is_some());
    }

    #[test]
    fn clear_removes_single_id_or_all_blocks() {
        let mut store = RichBlockStore::new();
        store.feed_bytes(&osc_st(r#"{"id":"a","kind":"progress","value":10}"#));
        store.feed_bytes(&osc_st(r#"{"id":"b","kind":"progress","value":20}"#));
        assert_eq!(store.len(), 2);

        store.feed_bytes(&osc_st(r#"{"op":"clear","id":"a"}"#));
        assert!(store.get("a").is_none());
        assert!(store.get("b").is_some());

        store.feed_bytes(&osc_st("op=clear"));
        assert!(store.is_empty());
    }

    #[test]
    fn strips_bidi_controls_script_tags_and_javascript_urls() {
        let mut store = RichBlockStore::new();
        let hostile = osc_st(
            r#"{
                "id": "safe\u202Eid",
                "kind": "markdown",
                "title": "Hello\u202E\u0007World<script>alert(1)</script>",
                "body": "Look [here](JaVa\tScRiPt:alert(1)) and <SCRIPT src='x'>evil()</SCRIPT> <iframe src='x'>bad</iframe> and jajavascript:vascript:pwn() \u202E\u200B\u001B[31mok"
            }"#,
        );
        assert_eq!(store.feed_bytes(&hostile), 1);
        let block = store.get("safeid").expect("sanitized id");
        assert_eq!(block.title.as_deref(), Some("HelloWorld"));
        let RichBlockContent::Markdown { body } = &block.content else {
            panic!("expected markdown");
        };
        assert!(!body.to_ascii_lowercase().contains("<script"));
        assert!(!body.to_ascii_lowercase().contains("<iframe"));
        assert!(!body.to_ascii_lowercase().contains("javascript:"));
        assert!(!body.contains('\u{202E}'));
        assert!(!body.contains('\u{200B}'));
        assert!(!body.contains('\x1b'));
        assert!(body.contains("ok"));
    }

    #[test]
    fn strips_unclosed_script_and_vbscript_and_data_html() {
        let stripped = sanitize_multiline("before <script>alert(1) still open", MAX_BODY_BYTES);
        assert_eq!(stripped, "before ");

        let nested = sanitize_multiline(
            "before <scr<script></script>ipt>pwn</script> after",
            MAX_BODY_BYTES,
        );
        assert_eq!(nested, "before  after");

        let urls = sanitize_single_line(
            "vbscript:msgbox(1) data:text/html,<script>x</script>",
            MAX_STATUS_VALUE_BYTES,
        );
        assert!(!urls.to_ascii_lowercase().contains("vbscript:"));
        assert!(!urls.to_ascii_lowercase().contains("data:text/html"));
        assert!(!urls.to_ascii_lowercase().contains("<script"));
    }
}
