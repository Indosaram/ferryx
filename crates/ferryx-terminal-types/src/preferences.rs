use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;

pub const DEFAULT_TERMINAL_FONT_FAMILY: &str = "monospace";
pub const DEFAULT_MACOS_OPTION_AS_ALT: bool = false;
pub const DEFAULT_TERMINAL_FONT_SIZE: f32 = 13.0;
pub const DEFAULT_SCROLLBACK_LINES: usize = 50_000;
/// Daemon-wide retained-scrollback budget. Covers retained scrollback only: live screens,
/// graphics, replay logs, queues and snapshots are bounded independently so a moved allocation
/// cannot hide inside this number.
pub const DEFAULT_SCROLLBACK_BUDGET_BYTES: usize = 1536 * 1024 * 1024; // 1.5 GiB
/// Smallest retained history a session may be trimmed to. Also the admission unit: the daemon
/// admits `budget / MIN_SESSION_HISTORY_BYTES` sessions (307 at the default budget) instead of
/// ever admitting one with a silent zero-history allotment.
pub const MIN_SESSION_HISTORY_BYTES: usize = 5 * 1024 * 1024;
/// A session's whole daemon footprint stays within 10 MiB, images included: this history, the
/// screen mirror's scrollback (2 MiB) and decoded images (0.5 MiB for each of its two screens),
/// the recovery ring (0.5 MiB), the output broadcast (1 MiB of 16 KiB reads) and the reads queued
/// for the hub (0.5 MiB).
///
/// Largest retained history one session may hold however few sessions share the budget: the
/// per-session ceiling is `min(budget / live_sessions, MAX_SESSION_HISTORY_BYTES)`, floored at
/// [`MIN_SESSION_HISTORY_BYTES`]. Without it a lone busy session could pin the whole 1.5 GiB.
pub const MAX_SESSION_HISTORY_BYTES: usize = 5 * 1024 * 1024;
/// libghostty-vt's own `max_scrollback_bytes` default (~10 KiB, ~300-500 lines). `lifecycle.rs`
/// sets that option from the budget instead of unsetting it; every per-session byte ceiling the
/// budget derives must stay above this value, or the pruning that motivated the change returns.
pub const LIBGHOSTTY_DEFAULT_SCROLLBACK_BYTES: usize = 10_000;
/// Sessions the default budget admits: `floor(DEFAULT_SCROLLBACK_BUDGET_BYTES /
/// MIN_SESSION_HISTORY_BYTES)` = 307. It is derived, not configured separately, so changing the
/// budget changes the limit coherently; a deployment with a smaller budget gets a proportionally
/// lower limit rather than an undefined state.
pub const MAX_CONCURRENT_SESSIONS: usize =
    DEFAULT_SCROLLBACK_BUDGET_BYTES / MIN_SESSION_HISTORY_BYTES;
const _: () = assert!(MAX_CONCURRENT_SESSIONS > 0);
const _: () = assert!(MIN_SESSION_HISTORY_BYTES > LIBGHOSTTY_DEFAULT_SCROLLBACK_BYTES);
const _: () = assert!(MAX_SESSION_HISTORY_BYTES >= MIN_SESSION_HISTORY_BYTES);
/// Deployment override for [`DEFAULT_SCROLLBACK_BUDGET_BYTES`]. A reduced-budget deployment gets
/// a proportionally lower admission limit instead of over-committing; the value is validated, never
/// trusted, so a typo cannot produce an undefined state.
pub const SCROLLBACK_BUDGET_ENV: &str = "FERRYX_SCROLLBACK_BUDGET_BYTES";
/// Deployment override for [`MIN_SESSION_HISTORY_BYTES`]. Must stay strictly above libghostty's own
/// default, or the premature pruning this budget replaced comes back.
pub const MIN_SESSION_HISTORY_ENV: &str = "FERRYX_MIN_SESSION_HISTORY_BYTES";
/// Deployment override for [`MAX_SESSION_HISTORY_BYTES`]. Must stay strictly above libghostty's own
/// default for the same reason as the minimum; an unusable value falls back to the default.
pub const MAX_SESSION_HISTORY_ENV: &str = "FERRYX_MAX_SESSION_HISTORY_BYTES";

/// Share of physical memory the default budget takes: 5 %. Every daemon generation holds its own
/// budget, and a 16 GB laptop running the fixed 1.5 GiB default swapped.
pub const SCROLLBACK_BUDGET_MEMORY_PERCENT: u64 = 5;
/// Floor of the memory-derived default, so a small machine still keeps useful history.
pub const MIN_DEFAULT_SCROLLBACK_BUDGET_BYTES: usize = 256 * 1024 * 1024;

/// The default `(budget_bytes, min_session_bytes)` for a machine with `physical_memory` bytes:
/// [`SCROLLBACK_BUDGET_MEMORY_PERCENT`] of it, between [`MIN_DEFAULT_SCROLLBACK_BUDGET_BYTES`] and
/// [`DEFAULT_SCROLLBACK_BUDGET_BYTES`]. The per-session floor shrinks with the budget so the daemon
/// still admits [`MAX_CONCURRENT_SESSIONS`] sessions; a smaller budget trims history, never tabs.
/// An unknown memory size keeps the fixed defaults. Pure so tests never read the host.
pub fn default_scrollback_budget(physical_memory: Option<u64>) -> (usize, usize) {
    let Some(memory) = physical_memory.filter(|memory| *memory > 0) else {
        return (DEFAULT_SCROLLBACK_BUDGET_BYTES, MIN_SESSION_HISTORY_BYTES);
    };
    let share =
        usize::try_from(memory / 100 * SCROLLBACK_BUDGET_MEMORY_PERCENT).unwrap_or(usize::MAX);
    let budget = share.clamp(
        MIN_DEFAULT_SCROLLBACK_BUDGET_BYTES,
        DEFAULT_SCROLLBACK_BUDGET_BYTES,
    );
    let min = (budget / MAX_CONCURRENT_SESSIONS).min(MIN_SESSION_HISTORY_BYTES);
    validated_scrollback_budget(budget, min)
}

/// The budget/minimum pair for `raw` overrides, falling back to the defaults whenever the pair is
/// unusable: unparsable, zero, a minimum at or below libghostty's default, or a minimum larger than
/// the budget. Pure so the deterministic tests never touch the process environment.
pub fn scrollback_budget_from(raw: (Option<&str>, Option<&str>)) -> (usize, usize) {
    scrollback_budget_with_default(
        raw,
        (DEFAULT_SCROLLBACK_BUDGET_BYTES, MIN_SESSION_HISTORY_BYTES),
    )
}

/// [`scrollback_budget_from`] with `default` standing in for a side that is not overridden.
pub fn scrollback_budget_with_default(
    raw: (Option<&str>, Option<&str>),
    default: (usize, usize),
) -> (usize, usize) {
    let budget = raw
        .0
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(default.0);
    let min = raw
        .1
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(default.1);
    validated_scrollback_budget(budget, min)
}

/// [`scrollback_budget_from`]'s validation for an already-parsed pair, so a caller that holds the
/// numbers (a `for_daemon_with_budget` test, a fork of the daemon) gets the same fallback instead
/// of a second copy of the rule. Unusable means: a zero budget, a minimum at or below libghostty's
/// own default, or a minimum larger than the budget.
pub fn validated_scrollback_budget(budget: usize, min: usize) -> (usize, usize) {
    if budget == 0 || min <= LIBGHOSTTY_DEFAULT_SCROLLBACK_BYTES || min > budget {
        return (DEFAULT_SCROLLBACK_BUDGET_BYTES, MIN_SESSION_HISTORY_BYTES);
    }
    (budget, min)
}

/// The per-session cap for a `raw` override: [`MAX_SESSION_HISTORY_BYTES`] unless the value parses
/// to a number above libghostty's own default. Pure so tests never touch the environment.
pub fn max_session_history_from(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|max| *max > LIBGHOSTTY_DEFAULT_SCROLLBACK_BYTES)
        .unwrap_or(MAX_SESSION_HISTORY_BYTES)
}

/// The configured per-session retained-history cap.
pub fn configured_max_session_history() -> usize {
    max_session_history_from(env::var(MAX_SESSION_HISTORY_ENV).ok().as_deref())
}
/// The retained-scrollback ceiling a freshly created native terminal starts with, before the
/// output hub narrows it to its session's share. `create_native_terminal` sets the byte option to
/// this instead of leaving it unset, so even a parser built outside a session's accounting is
/// bounded rather than unbounded. It is not `MAX_SESSION_HISTORY_BYTES`:
/// a GUI pane parser lives in the app, outside the daemon session's accounting, and has to hold the
/// 50,000-line preference that applies beneath it.
pub const NATIVE_SCROLLBACK_CEILING_BYTES: usize = 64 * 1024 * 1024;

/// The hard lower bound for any per-session byte ceiling: strictly above libghostty-vt's ~10 KiB
/// default, because `lifecycle.rs` replaces that default precisely to stop its premature pruning.
/// A ceiling at or below it would silently restore the pruning that change removed.
pub fn native_scrollback_floor_bytes() -> usize {
    LIBGHOSTTY_DEFAULT_SCROLLBACK_BYTES + 1
}

/// Same key and default as Ghostty 1.4 `scrollback-compression`.
pub const DEFAULT_SCROLLBACK_COMPRESSION: bool = true;
/// Persist redacted, compressed scrollback tails across daemon restarts and host reboots.
pub const DEFAULT_PERSIST_SCROLLBACK_ACROSS_REBOOTS: bool = true;

fn default_scrollback() -> usize {
    DEFAULT_SCROLLBACK_LINES
}

fn default_scrollback_compression() -> bool {
    DEFAULT_SCROLLBACK_COMPRESSION
}

fn default_persist_scrollback_across_reboots() -> bool {
    DEFAULT_PERSIST_SCROLLBACK_ACROSS_REBOOTS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalThemeColors {
    pub background: String,
    pub foreground: String,
    pub cursor: String,
    pub cursor_accent: String,
    pub selection_background: String,
    pub selection_foreground: Option<String>,
    pub black: String,
    pub red: String,
    pub green: String,
    pub yellow: String,
    pub blue: String,
    pub magenta: String,
    pub cyan: String,
    pub white: String,
    pub bright_black: String,
    pub bright_red: String,
    pub bright_green: String,
    pub bright_yellow: String,
    pub bright_blue: String,
    pub bright_magenta: String,
    pub bright_cyan: String,
    pub bright_white: String,
    pub extended_ansi: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub palette_overrides: Vec<(u8, String)>,
}

impl Default for TerminalThemeColors {
    fn default() -> Self {
        Self {
            background: "#282c34".to_string(),
            foreground: "#ffffff".to_string(),
            cursor: "#ffffff".to_string(),
            cursor_accent: "#282c34".to_string(),
            selection_background: "#52525299".to_string(),
            selection_foreground: None,
            black: "#1d1f21".to_string(),
            red: "#cc6666".to_string(),
            green: "#b5bd68".to_string(),
            yellow: "#f0c674".to_string(),
            blue: "#81a2be".to_string(),
            magenta: "#b294bb".to_string(),
            cyan: "#8abeb7".to_string(),
            white: "#c5c8c6".to_string(),
            bright_black: "#666666".to_string(),
            bright_red: "#d54e53".to_string(),
            bright_green: "#b9ca4a".to_string(),
            bright_yellow: "#e7c547".to_string(),
            bright_blue: "#7aa6da".to_string(),
            bright_magenta: "#c397d8".to_string(),
            bright_cyan: "#70c0b1".to_string(),
            bright_white: "#eaeaea".to_string(),
            extended_ansi: Vec::new(),
            palette_overrides: Vec::new(),
        }
    }
}

impl TerminalThemeColors {
    /// The built-in light palette, used under a light appearance when the Ghostty import
    /// declares no theme and no background of its own.
    pub fn light() -> Self {
        Self {
            background: "#fafafa".to_string(),
            foreground: "#383a42".to_string(),
            cursor: "#526eff".to_string(),
            cursor_accent: "#fafafa".to_string(),
            selection_background: "#bfceff99".to_string(),
            selection_foreground: None,
            black: "#383a42".to_string(),
            red: "#e45649".to_string(),
            green: "#50a14f".to_string(),
            yellow: "#c18401".to_string(),
            blue: "#4078f2".to_string(),
            magenta: "#a626a4".to_string(),
            cyan: "#0184bc".to_string(),
            white: "#a0a1a7".to_string(),
            bright_black: "#696c77".to_string(),
            bright_red: "#ca1243".to_string(),
            bright_green: "#3e953a".to_string(),
            bright_yellow: "#986801".to_string(),
            bright_blue: "#2f5af3".to_string(),
            bright_magenta: "#950095".to_string(),
            bright_cyan: "#0997b3".to_string(),
            bright_white: "#fafafa".to_string(),
            extended_ansi: Vec::new(),
            palette_overrides: Vec::new(),
        }
    }

    /// Default colors for `appearance`.
    pub fn for_appearance(appearance: TerminalAppearance) -> Self {
        match appearance {
            TerminalAppearance::Light => Self::light(),
            TerminalAppearance::Dark => Self::default(),
        }
    }
}

/// Whether app windows can show what is behind them. Tauri creates transparent windows on macOS
/// only, so everywhere else the terminal background stays opaque.
pub const BACKGROUND_OPACITY_SUPPORTED: bool = cfg!(target_os = "macos");

/// Whether the glyph rasterizer shapes a run of characters. The Windows one draws them one by one.
pub const LIGATURES_SUPPORTED: bool = cfg!(not(target_os = "windows"));

const DEFAULT_BACKGROUND_OPACITY: f32 = 1.0;

fn default_background_opacity() -> f32 {
    DEFAULT_BACKGROUND_OPACITY
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GhosttyTerminalConfig {
    pub font_family: Option<String>,
    pub font_size: Option<f32>,
    pub macos_option_as_alt: Option<bool>,
    pub cursor_style: Option<String>,
    pub cursor_color: Option<String>,
    pub cursor_text: Option<String>,
    pub background: Option<String>,
    pub foreground: Option<String>,
    pub selection_background: Option<String>,
    pub selection_foreground: Option<String>,
    pub palette: HashMap<u8, String>,
    pub theme_name: Option<String>,
    pub scrollback_limit: Option<usize>,
    pub scrollback_compression: Option<bool>,
    pub cursor_blink: Option<bool>,
    pub ligatures: Option<bool>,
    pub window_padding_x: Option<u32>,
    pub window_padding_y: Option<u32>,
    pub background_opacity: Option<f32>,
    /// Files named by `config-file`. Only the Ghostty CLI merges them.
    pub config_files: Vec<String>,
    /// Keys with a value Ferryx cannot honor, sorted.
    pub unsupported_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GhosttyConfigError {
    #[error("malformed Ghostty config line {line}: expected key = value")]
    MalformedLine { line: usize },
    #[error("Ghostty config key 'macos-option-as-alt' on line {line} must be true, false, left, right, or both")]
    InvalidMacosOptionAsAlt { line: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalPreferencesSource {
    Defaults,
    Ghostty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalPreferencesStatus {
    Imported,
    Absent,
    Malformed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalPreferences {
    pub font_family: String,
    pub font_size: f32,
    pub macos_option_as_alt: bool,
    pub cursor_style: String,
    pub theme: TerminalThemeColors,
    pub source: TerminalPreferencesSource,
    pub status: TerminalPreferencesStatus,
    pub source_path: Option<PathBuf>,
    #[serde(default)]
    pub default_shell: Option<String>,
    #[serde(default = "default_scrollback")]
    pub scrollback: usize,
    /// Compress idle scrollback in memory (Ghostty `scrollback-compression`).
    #[serde(default = "default_scrollback_compression")]
    pub scrollback_compression: bool,
    /// Persist redacted, compressed terminal scrollback tails across restarts and reboots.
    #[serde(default = "default_persist_scrollback_across_reboots")]
    pub persist_scrollback_across_reboots: bool,
    /// Return a scrolled-up viewport to the bottom on new output. Off keeps the reader's place.
    #[serde(default)]
    pub scroll_on_output: bool,
    #[serde(default)]
    pub cursor_blink: bool,
    /// Join operator runs such as `=>` into the font's ligatures.
    #[serde(default)]
    pub ligatures: bool,
    /// Space left and right of the grid in logical pixels. The UI insets the native surface by it.
    #[serde(default)]
    pub window_padding_x: u32,
    #[serde(default)]
    pub window_padding_y: u32,
    /// Opacity of the default background, 0 to 1.
    #[serde(default = "default_background_opacity")]
    pub background_opacity: f32,
    /// Keys set in the user's Ghostty config that Ferryx cannot honor; the settings warn about them.
    #[serde(default)]
    pub unsupported_ghostty_keys: Vec<String>,
}

impl TerminalPreferences {
    fn defaults(status: TerminalPreferencesStatus, source_path: Option<PathBuf>) -> Self {
        Self {
            font_family: DEFAULT_TERMINAL_FONT_FAMILY.to_string(),
            font_size: DEFAULT_TERMINAL_FONT_SIZE,
            macos_option_as_alt: DEFAULT_MACOS_OPTION_AS_ALT,
            cursor_style: "block".to_string(),
            theme: TerminalThemeColors::default(),
            source: TerminalPreferencesSource::Defaults,
            status,
            source_path,
            default_shell: None,
            scrollback: DEFAULT_SCROLLBACK_LINES,
            scrollback_compression: DEFAULT_SCROLLBACK_COMPRESSION,
            persist_scrollback_across_reboots: DEFAULT_PERSIST_SCROLLBACK_ACROSS_REBOOTS,
            scroll_on_output: false,
            cursor_blink: false,
            ligatures: false,
            window_padding_x: 0,
            window_padding_y: 0,
            background_opacity: DEFAULT_BACKGROUND_OPACITY,
            unsupported_ghostty_keys: Vec::new(),
        }
    }

    fn imported(config: GhosttyTerminalConfig, source_path: PathBuf) -> Self {
        let mut theme = TerminalThemeColors::default();
        if let Some(bg) = config.background {
            theme.background = bg;
        }
        if let Some(fg) = config.foreground {
            theme.foreground = fg;
        }
        if let Some(cursor) = config.cursor_color {
            theme.cursor = cursor;
        }
        if let Some(cursor_text) = config.cursor_text {
            theme.cursor_accent = cursor_text;
        }
        if let Some(sel) = config.selection_background {
            theme.selection_background = sel;
        }
        if let Some(sel_fg) = config.selection_foreground {
            theme.selection_foreground = Some(sel_fg);
        }

        let palette_map: [(&str, &mut String); 16] = [
            ("0", &mut theme.black),
            ("1", &mut theme.red),
            ("2", &mut theme.green),
            ("3", &mut theme.yellow),
            ("4", &mut theme.blue),
            ("5", &mut theme.magenta),
            ("6", &mut theme.cyan),
            ("7", &mut theme.white),
            ("8", &mut theme.bright_black),
            ("9", &mut theme.bright_red),
            ("10", &mut theme.bright_green),
            ("11", &mut theme.bright_yellow),
            ("12", &mut theme.bright_blue),
            ("13", &mut theme.bright_magenta),
            ("14", &mut theme.bright_cyan),
            ("15", &mut theme.bright_white),
        ];

        for (idx_str, target) in palette_map {
            if let Ok(idx) = idx_str.parse::<u8>() {
                if let Some(color) = config.palette.get(&idx) {
                    *target = color.clone();
                }
            }
        }

        let mut extended = Vec::new();
        for idx in 16u8..=255u8 {
            if let Some(color) = config.palette.get(&idx) {
                extended.push(color.clone());
            }
        }
        theme.extended_ansi = extended;

        let mut palette_overrides: Vec<(u8, String)> = config.palette.into_iter().collect();
        palette_overrides.sort_by_key(|(idx, _)| *idx);
        theme.palette_overrides = palette_overrides;

        let cursor_style = match config.cursor_style.as_deref() {
            Some("bar") => "bar".to_string(),
            Some("underline") => "underline".to_string(),
            _ => "block".to_string(),
        };

        Self {
            font_family: config
                .font_family
                .unwrap_or_else(|| DEFAULT_TERMINAL_FONT_FAMILY.to_string()),
            font_size: config.font_size.unwrap_or(DEFAULT_TERMINAL_FONT_SIZE),
            macos_option_as_alt: config
                .macos_option_as_alt
                .unwrap_or(DEFAULT_MACOS_OPTION_AS_ALT),
            cursor_style,
            theme,
            source: TerminalPreferencesSource::Ghostty,
            status: TerminalPreferencesStatus::Imported,
            source_path: Some(source_path),
            default_shell: None,
            scrollback: config.scrollback_limit.unwrap_or(DEFAULT_SCROLLBACK_LINES),
            scrollback_compression: config
                .scrollback_compression
                .unwrap_or(DEFAULT_SCROLLBACK_COMPRESSION),
            persist_scrollback_across_reboots: DEFAULT_PERSIST_SCROLLBACK_ACROSS_REBOOTS,
            scroll_on_output: false,
            cursor_blink: config.cursor_blink.unwrap_or(false),
            ligatures: config.ligatures.unwrap_or(false),
            window_padding_x: config.window_padding_x.unwrap_or(0),
            window_padding_y: config.window_padding_y.unwrap_or(0),
            background_opacity: config
                .background_opacity
                .unwrap_or(DEFAULT_BACKGROUND_OPACITY),
            unsupported_ghostty_keys: config.unsupported_keys,
        }
    }
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn normalize_color(color: &str) -> String {
    let trimmed = unquote(color).trim();
    if (trimmed.len() == 6 || trimmed.len() == 8) && trimmed.chars().all(|c| c.is_ascii_hexdigit())
    {
        format!("#{}", trimmed)
    } else {
        trimmed.to_string()
    }
}

/// Splits one `font-feature` entry (`-calt`, `liga=0`, `"ss01" on`) into its tag and state.
fn parse_font_feature(feature: &str) -> (&str, bool) {
    let feature = feature.trim();
    let (tag, enabled) = if let Some(tag) = feature.strip_prefix('-') {
        (tag, false)
    } else if let Some((tag, value)) = feature.split_once(['=', ' ']) {
        (tag, !matches!(value.trim(), "0" | "off"))
    } else {
        (feature, true)
    };
    (
        tag.trim_start_matches('+').trim_matches(['"', '\'']),
        enabled,
    )
}

/// Parses `window-padding-x`/`-y`: one value for both sides, or `first,second`. The flag is false
/// when the sides differ, which the surface inset cannot express.
fn parse_window_padding(value: &str) -> Option<(u32, bool)> {
    let mut sides = value.split(',').map(|side| side.trim().parse::<u32>().ok());
    let first = sides.next()??;
    let second = sides.next().unwrap_or(Some(first))?;
    Some((first, first == second))
}

pub fn parse_ghostty_config(input: &str) -> Result<GhosttyTerminalConfig, GhosttyConfigError> {
    let mut font_families: Vec<String> = Vec::new();
    let mut font_size: Option<f32> = None;
    let mut macos_option_as_alt: Option<bool> = None;
    let mut cursor_style: Option<String> = None;
    let mut cursor_color: Option<String> = None;
    let mut cursor_text: Option<String> = None;
    let mut background: Option<String> = None;
    let mut foreground: Option<String> = None;
    let mut selection_background: Option<String> = None;
    let mut selection_foreground: Option<String> = None;
    let mut palette: HashMap<u8, String> = HashMap::new();
    let mut theme_name: Option<String> = None;
    let mut scrollback_limit: Option<usize> = None;
    let mut scrollback_compression: Option<bool> = None;
    let mut cursor_blink: Option<bool> = None;
    let mut ligatures: Option<bool> = None;
    let mut window_padding_x: Option<u32> = None;
    let mut window_padding_y: Option<u32> = None;
    let mut background_opacity: Option<f32> = None;
    let mut config_files: Vec<String> = Vec::new();
    let mut unsupported_keys: BTreeSet<String> = BTreeSet::new();

    for (index, raw_line) in input.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let Some((raw_key, raw_value)) = line.split_once('=') else {
            return Err(GhosttyConfigError::MalformedLine { line: line_number });
        };
        let key = raw_key.trim();
        let value = raw_value.trim();

        match key {
            "font-family" => {
                let cleaned = unquote(value).trim();
                if cleaned.is_empty() {
                    font_families.clear();
                } else if !font_families.contains(&cleaned.to_string()) {
                    font_families.push(cleaned.to_string());
                }
            }
            "font-size" => {
                let cleaned = unquote(value).trim();
                if cleaned.is_empty() {
                    font_size = None;
                } else if let Ok(size) = cleaned.parse::<f32>() {
                    if size > 0.0 {
                        font_size = Some(size);
                    }
                }
            }
            "macos-option-as-alt" => {
                let cleaned = unquote(value).trim();
                if cleaned.is_empty() {
                    macos_option_as_alt = None;
                } else {
                    let parsed = if cleaned.eq_ignore_ascii_case("true")
                        || cleaned.eq_ignore_ascii_case("left")
                        || cleaned.eq_ignore_ascii_case("right")
                        || cleaned.eq_ignore_ascii_case("both")
                    {
                        true
                    } else if cleaned.eq_ignore_ascii_case("false") {
                        false
                    } else {
                        return Err(GhosttyConfigError::InvalidMacosOptionAsAlt {
                            line: line_number,
                        });
                    };
                    macos_option_as_alt = Some(parsed);
                }
            }
            "cursor-style" => {
                let cleaned = unquote(value).trim();
                if !cleaned.is_empty() {
                    if matches!(cleaned, "block" | "bar" | "underline") {
                        unsupported_keys.remove(key);
                    } else {
                        unsupported_keys.insert(key.to_string());
                    }
                    cursor_style = Some(cleaned.to_string());
                }
            }
            "cursor-style-blink" => {
                cursor_blink = match unquote(value).trim() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                };
            }
            "font-feature" => {
                let cleaned = unquote(value).trim();
                if cleaned.is_empty() {
                    ligatures = None;
                    unsupported_keys.remove(key);
                    continue;
                }
                for feature in cleaned.split(',') {
                    match parse_font_feature(feature) {
                        ("calt" | "liga" | "clig", enabled) => {
                            ligatures = Some(enabled);
                            if enabled && !LIGATURES_SUPPORTED {
                                unsupported_keys.insert(key.to_string());
                            }
                        }
                        // Discretionary ligatures are never on.
                        ("dlig", false) => {}
                        _ => {
                            unsupported_keys.insert(key.to_string());
                        }
                    }
                }
            }
            "window-padding-x" | "window-padding-y" => {
                let padding = parse_window_padding(unquote(value));
                if padding.is_some_and(|(_, symmetric)| !symmetric) {
                    unsupported_keys.insert(key.to_string());
                } else {
                    unsupported_keys.remove(key);
                }
                let target = if key == "window-padding-x" {
                    &mut window_padding_x
                } else {
                    &mut window_padding_y
                };
                *target = padding.map(|(size, _)| size);
            }
            "background-opacity" => {
                background_opacity = unquote(value)
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|opacity| opacity.is_finite())
                    .map(|opacity| opacity.clamp(0.0, 1.0));
                if !BACKGROUND_OPACITY_SUPPORTED
                    && background_opacity.is_some_and(|opacity| opacity < 1.0)
                {
                    unsupported_keys.insert(key.to_string());
                } else {
                    unsupported_keys.remove(key);
                }
            }
            "config-file" => {
                let cleaned = unquote(value).trim();
                if cleaned.is_empty() {
                    config_files.clear();
                } else {
                    config_files.push(cleaned.to_string());
                }
            }
            "cursor-color" => {
                let cleaned = unquote(value).trim();
                if !cleaned.is_empty() {
                    cursor_color = Some(normalize_color(cleaned));
                }
            }
            "cursor-text" => {
                let cleaned = unquote(value).trim();
                if !cleaned.is_empty() {
                    cursor_text = Some(normalize_color(cleaned));
                }
            }
            "background" => {
                let cleaned = unquote(value).trim();
                if !cleaned.is_empty() {
                    background = Some(normalize_color(cleaned));
                }
            }
            "foreground" => {
                let cleaned = unquote(value).trim();
                if !cleaned.is_empty() {
                    foreground = Some(normalize_color(cleaned));
                }
            }
            "selection-background" => {
                let cleaned = unquote(value).trim();
                if !cleaned.is_empty() {
                    selection_background = Some(normalize_color(cleaned));
                }
            }
            "selection-foreground" => {
                let cleaned = unquote(value).trim();
                if !cleaned.is_empty() {
                    selection_foreground = Some(normalize_color(cleaned));
                }
            }
            "theme" => {
                let cleaned = unquote(value).trim();
                if !cleaned.is_empty() {
                    theme_name = Some(cleaned.to_string());
                }
            }
            "scrollback-limit" | "scrollback-limit-lines" => {
                let cleaned = unquote(value).trim();
                if cleaned == "unlimited" {
                    scrollback_limit = Some(100_000);
                } else if let Ok(parsed) = cleaned.parse::<usize>() {
                    scrollback_limit = Some(parsed.clamp(1_000, 500_000));
                }
            }
            "scrollback-compression" => {
                let cleaned = unquote(value).trim();
                scrollback_compression = if cleaned.is_empty() {
                    None
                } else {
                    Some(cleaned == "true")
                };
            }
            "palette" => {
                let cleaned = unquote(value).trim();
                if let Some((idx_str, color_str)) = cleaned.split_once('=') {
                    let trimmed_idx = idx_str.trim();
                    let parsed_idx = if let Some(hex) = trimmed_idx
                        .strip_prefix("0x")
                        .or_else(|| trimmed_idx.strip_prefix("0X"))
                    {
                        u8::from_str_radix(hex, 16).ok()
                    } else {
                        trimmed_idx.parse::<u8>().ok()
                    };
                    if let Some(idx) = parsed_idx {
                        palette.insert(idx, normalize_color(color_str.trim()));
                    }
                }
            }
            // An empty value restores Ghostty's default, so there is nothing to honor.
            _ if unquote(value).trim().is_empty() => {
                unsupported_keys.remove(key);
            }
            _ => {
                unsupported_keys.insert(key.to_string());
            }
        }
    }

    let font_family = if font_families.is_empty() {
        None
    } else {
        let mut parts: Vec<String> = font_families.clone();
        if !parts.iter().any(|p| p.eq_ignore_ascii_case("monospace")) {
            parts.push("monospace".to_string());
        }
        Some(parts.join(", "))
    };

    Ok(GhosttyTerminalConfig {
        font_family,
        font_size,
        macos_option_as_alt,
        cursor_style,
        cursor_color,
        cursor_text,
        background,
        foreground,
        selection_background,
        selection_foreground,
        palette,
        theme_name,
        scrollback_limit,
        scrollback_compression,
        cursor_blink,
        ligatures,
        window_padding_x,
        window_padding_y,
        background_opacity,
        config_files,
        unsupported_keys: unsupported_keys.into_iter().collect(),
    })
}

/// Resolved app appearance the terminal theme follows.
///
/// Dark is the default so a process that never received an appearance keeps the historical
/// dark-variant behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalAppearance {
    Light,
    #[default]
    Dark,
}

/// Selects the theme name that applies to the terminal surface for `appearance`.
///
/// Ghostty supports `light:<name>,dark:<name>`: the side matching the resolved app appearance
/// wins. When only one side is declared that side applies to both appearances (no light palette
/// is invented), and a plain theme name is returned unchanged.
fn theme_name_for_appearance(raw: &str, appearance: TerminalAppearance) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut light = None;
    let mut dark = None;
    for part in trimmed.split(',') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("dark:") {
            dark = Some(rest.trim().to_string());
        } else if let Some(rest) = part.strip_prefix("light:") {
            light = Some(rest.trim().to_string());
        }
    }
    let (preferred, fallback) = match appearance {
        TerminalAppearance::Light => (light, dark),
        TerminalAppearance::Dark => (dark, light),
    };
    preferred.or(fallback).or_else(|| Some(trimmed.to_string()))
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_ghostty_binary_on_path() -> Option<PathBuf> {
    find_ghostty_binary_in(&env::var_os("PATH")?)
}

/// The PATH value is a parameter so tests never mutate the process environment, which every
/// parallel test thread that spawns a child (git, shells) reads at the same time.
fn find_ghostty_binary_in(path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in env::split_paths(path_var) {
        let candidate = dir.join(if cfg!(windows) {
            "ghostty.exe"
        } else {
            "ghostty"
        });
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Theme directories shipped next to a Ghostty binary (bundle layout, then share layout).
fn ghostty_bin_theme_candidates(ghostty_bin: &Path, name: &str) -> Vec<PathBuf> {
    let Some(bin_dir) = ghostty_bin.parent() else {
        return Vec::new();
    };
    vec![
        bin_dir.join("..").join("ghostty").join("themes").join(name),
        bin_dir
            .join("..")
            .join("share")
            .join("ghostty")
            .join("themes")
            .join(name),
    ]
}

/// Environment-derived directories where Ghostty may keep its configuration.
///
/// Windows normally defines neither `HOME` nor `XDG_CONFIG_HOME`; Ghostty stores its config under
/// `%LOCALAPPDATA%\ghostty` there, with `%APPDATA%` as the secondary convention. Factored into a
/// value type so the candidate roots stay unit-testable without mutating the process environment.
struct GhosttyEnvRoots {
    home: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    app_data: Option<PathBuf>,
}

impl GhosttyEnvRoots {
    fn from_env() -> Self {
        Self {
            // Windows uses `USERPROFILE` instead of `HOME`.
            home: env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .map(PathBuf::from),
            xdg_config_home: env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            local_app_data: env::var_os("LOCALAPPDATA").map(PathBuf::from),
            app_data: env::var_os("APPDATA").map(PathBuf::from),
        }
    }

    /// Ghostty config directories, in lookup order.
    ///
    /// The list is empty only when the process carries no home directory, no `XDG_CONFIG_HOME`,
    /// and neither `LOCALAPPDATA` nor `APPDATA`. That is an explicit "no known config location"
    /// outcome, not a missing default: the caller then reports the import as absent with no
    /// source path instead of probing an invented location.
    fn config_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(xdg_config_home) = &self.xdg_config_home {
            dirs.push(xdg_config_home.join("ghostty"));
        }
        if let Some(home) = &self.home {
            dirs.push(home.join(".config").join("ghostty"));
        }
        if let Some(local_app_data) = &self.local_app_data {
            dirs.push(local_app_data.join("ghostty"));
        }
        if let Some(app_data) = &self.app_data {
            dirs.push(app_data.join("ghostty"));
        }
        dirs
    }
}

/// Config file names searched inside each Ghostty config directory.
const GHOSTTY_CONFIG_FILE_NAMES: [&str; 2] = ["config.ghostty", "config"];

fn config_candidates_from_roots(roots: &GhosttyEnvRoots) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for dir in roots.config_dirs() {
        for file_name in GHOSTTY_CONFIG_FILE_NAMES {
            candidates.push(dir.join(file_name));
        }
    }
    candidates
}

fn theme_candidates_from_roots(roots: &GhosttyEnvRoots, name: &str) -> Vec<PathBuf> {
    roots
        .config_dirs()
        .into_iter()
        .map(|dir| dir.join("themes").join(name))
        .collect()
}

/// Ghostty theme lookup order: user theme dir, then the shipped resources theme dir.
/// A theme name containing path separators is only honored when absolute.
///
/// An empty list is an explicit "nothing to inspect" outcome: the theme name is unusable, or the
/// process exposes no config root and no shipped theme directory was found. Callers then leave the
/// config's own colors in place rather than falling back to a guessed path.
fn theme_config_candidates(name: &str, appearance: TerminalAppearance) -> Vec<PathBuf> {
    let Some(name) = theme_name_for_appearance(name, appearance) else {
        return Vec::new();
    };
    let path = Path::new(&name);
    if path.is_absolute() {
        return vec![path.to_path_buf()];
    }
    if name.contains(std::path::MAIN_SEPARATOR) {
        return Vec::new();
    }

    let mut candidates = theme_candidates_from_roots(&GhosttyEnvRoots::from_env(), &name);
    if let Some(ghostty_bin) = find_ghostty_binary_on_path() {
        candidates.extend(ghostty_bin_theme_candidates(&ghostty_bin, &name));
    }
    if let Some(resources_dir) = env::var_os("GHOSTTY_RESOURCES_DIR") {
        candidates.push(PathBuf::from(resources_dir).join("themes").join(&name));
    }
    if cfg!(target_os = "macos") {
        candidates.push(
            PathBuf::from("/Applications/Ghostty.app/Contents/Resources/ghostty/themes")
                .join(&name),
        );
    }
    candidates
}

fn load_theme_config(name: &str, appearance: TerminalAppearance) -> Option<GhosttyTerminalConfig> {
    for candidate in theme_config_candidates(name, appearance) {
        let Ok(contents) = fs::read_to_string(&candidate) else {
            continue;
        };
        if let Ok(theme) = parse_ghostty_config(&contents) {
            return Some(theme);
        }
    }
    None
}

/// Applies theme colors underneath the config's own colors.
///
/// Ghostty semantics: a theme supplies the color baseline and any explicit `background`,
/// `foreground`, `palette`, ... entry in the config overrides it. Non-color options declared by a
/// theme file are ignored so a theme can never change font metrics.
pub(crate) fn merge_theme_defaults(
    config: &mut GhosttyTerminalConfig,
    theme: GhosttyTerminalConfig,
) {
    for (target, value) in [
        (&mut config.background, theme.background),
        (&mut config.foreground, theme.foreground),
        (&mut config.cursor_color, theme.cursor_color),
        (&mut config.cursor_text, theme.cursor_text),
        (&mut config.selection_background, theme.selection_background),
        (&mut config.selection_foreground, theme.selection_foreground),
    ] {
        if target.is_none() {
            *target = value;
        }
    }

    for (index, color) in theme.palette {
        config.palette.entry(index).or_insert(color);
    }
}

fn resolve_theme(
    mut config: GhosttyTerminalConfig,
    appearance: TerminalAppearance,
) -> GhosttyTerminalConfig {
    if let Some(name) = config.theme_name.clone() {
        if let Some(theme) = load_theme_config(&name, appearance) {
            merge_theme_defaults(&mut config, theme);
        }
    }
    config
}

fn try_load_from_ghostty_cli(appearance: TerminalAppearance) -> Option<GhosttyTerminalConfig> {
    let mut cmd = ferryx_foundation::util::no_window_command("ghostty");
    cmd.arg("+show-config");

    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    parse_ghostty_config(&text).ok().map(|mut config| {
        // The dump also lists what Ghostty itself adds, such as its default keybinds; warn only
        // about keys the user wrote.
        let roots = GhosttyEnvRoots::from_env();
        config.unsupported_keys =
            unsupported_keys_in_files(ghostty_config_candidates(), roots.home.as_deref());
        resolve_theme(config, appearance)
    })
}

/// Unsupported keys across `paths` and the files their `config-file` entries include, sorted.
fn unsupported_keys_in_files(mut paths: Vec<PathBuf>, home: Option<&Path>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut keys = BTreeSet::new();
    while let Some(path) = paths.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let Some(config) = fs::read_to_string(&path)
            .ok()
            .and_then(|contents| parse_ghostty_config(&contents).ok())
        else {
            continue;
        };
        for include in &config.config_files {
            // A leading `?` marks an include that may be missing.
            let include = unquote(include.trim_start_matches('?'));
            paths.push(match (include.strip_prefix("~/"), home) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => path.parent().unwrap_or(Path::new("")).join(include),
            });
        }
        keys.extend(config.unsupported_keys);
    }
    keys.into_iter().collect()
}

pub fn load_terminal_preferences_from_path(path: &Path) -> TerminalPreferences {
    load_terminal_preferences_from_path_for(path, TerminalAppearance::default())
}

/// Loads a Ghostty config file, resolving a `light:`/`dark:` theme for `appearance`.
pub fn load_terminal_preferences_from_path_for(
    path: &Path,
    appearance: TerminalAppearance,
) -> TerminalPreferences {
    match fs::read_to_string(path) {
        Ok(contents) => match parse_ghostty_config(&contents) {
            Ok(mut config) => {
                // Only the Ghostty CLI merges included files.
                if !config.config_files.is_empty() {
                    config.unsupported_keys.push("config-file".to_string());
                    config.unsupported_keys.sort();
                }
                imported_for(
                    resolve_theme(config, appearance),
                    path.to_path_buf(),
                    appearance,
                )
            }
            Err(_) => defaults_for(
                TerminalPreferencesStatus::Malformed,
                Some(path.to_path_buf()),
                appearance,
            ),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => defaults_for(
            TerminalPreferencesStatus::Absent,
            Some(path.to_path_buf()),
            appearance,
        ),
        Err(_) => defaults_for(
            TerminalPreferencesStatus::Malformed,
            Some(path.to_path_buf()),
            appearance,
        ),
    }
}

/// Defaults with the palette for `appearance`.
fn defaults_for(
    status: TerminalPreferencesStatus,
    source_path: Option<PathBuf>,
    appearance: TerminalAppearance,
) -> TerminalPreferences {
    let mut preferences = TerminalPreferences::defaults(status, source_path);
    preferences.theme = TerminalThemeColors::for_appearance(appearance);
    preferences
}

/// An import that declares no theme and no colors of its own takes the built-in palette for
/// `appearance`; any declared theme or color keeps the import exactly as written.
fn imported_for(
    config: GhosttyTerminalConfig,
    source_path: PathBuf,
    appearance: TerminalAppearance,
) -> TerminalPreferences {
    let declares_colors = config.theme_name.is_some()
        || config.background.is_some()
        || config.foreground.is_some()
        || config.cursor_color.is_some()
        || config.selection_background.is_some()
        || !config.palette.is_empty();
    let mut preferences = TerminalPreferences::imported(config, source_path);
    if !declares_colors {
        preferences.theme = TerminalThemeColors::for_appearance(appearance);
    }
    preferences
}

fn ghostty_config_candidates() -> Vec<PathBuf> {
    let roots = GhosttyEnvRoots::from_env();
    let mut candidates = Vec::new();

    if cfg!(target_os = "macos") {
        if let Some(home) = &roots.home {
            candidates.push(
                home.join("Library")
                    .join("Application Support")
                    .join("com.mitchellh.ghostty")
                    .join("config.ghostty"),
            );
            candidates.push(
                home.join("Library")
                    .join("Application Support")
                    .join("com.mitchellh.ghostty")
                    .join("config"),
            );
        }
    }

    // Empty only when no config root exists on this platform at all; the caller then reports the
    // import as absent with no source path instead of guessing a location.
    candidates.extend(config_candidates_from_roots(&roots));

    candidates.dedup();
    candidates
}

pub fn load_terminal_preferences() -> TerminalPreferences {
    load_terminal_preferences_for(TerminalAppearance::default())
}

/// Imports the Ghostty configuration, resolving a `light:`/`dark:` theme for `appearance`.
pub fn load_terminal_preferences_for(appearance: TerminalAppearance) -> TerminalPreferences {
    if let Some(cli_config) = try_load_from_ghostty_cli(appearance) {
        return imported_for(cli_config, PathBuf::from("ghostty"), appearance);
    }

    // An empty candidate list means no config root is known on this platform: the import is
    // reported absent with no source path. Otherwise the first candidate is surfaced as the
    // expected location even when the file does not exist yet.
    let candidates = ghostty_config_candidates();
    if let Some(path) = candidates.iter().find(|path| path.is_file()) {
        return load_terminal_preferences_from_path_for(path, appearance);
    }

    defaults_for(
        TerminalPreferencesStatus::Absent,
        candidates.into_iter().next(),
        appearance,
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalThemePaletteOverride {
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub foreground: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub selection_background: Option<String>,
}

fn is_valid_hex_color(value: &str) -> bool {
    let hex = value.strip_prefix('#').unwrap_or("");
    matches!(hex.len(), 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Local, user-set terminal preferences that take precedence over the Ghostty import.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TerminalPreferenceOverrides {
    pub font_family: Option<String>,
    pub font_size: Option<f32>,
    pub macos_option_as_alt: Option<bool>,
    pub shell: Option<String>,
    pub scrollback: Option<usize>,
    pub scrollback_compression: Option<bool>,
    pub persist_scrollback_across_reboots: Option<bool>,
    pub scroll_on_output: Option<bool>,
    pub cursor_style: Option<String>,
    pub cursor_blink: Option<bool>,
    pub ligatures: Option<bool>,
    pub background_opacity: Option<f32>,
    /// Space on every side of the grid in logical pixels, applied to both axes.
    pub padding: Option<u32>,
    /// Environment variables of the terminal profile in use, set on every new local shell. Read
    /// with [`terminal_shell_env`]; never part of [`TerminalPreferences`], which reaches the UI.
    pub env: BTreeMap<String, String>,
}

struct PreferenceCache {
    imported: Arc<TerminalPreferences>,
    overrides: TerminalPreferenceOverrides,
    appearance: TerminalAppearance,
    theme_palette: Option<TerminalThemePaletteOverride>,
    effective: Arc<TerminalPreferences>,
}

static PREFERENCE_CACHE: Mutex<Option<PreferenceCache>> = Mutex::new(None);

/// Serializes the Ghostty import so two callers cannot race a stale disk read into the
/// cache, while keeping that subprocess off `PREFERENCE_CACHE`: render and input paths
/// read the cache per frame and per keystroke, and must never wait on `ghostty
/// +show-config`.
static PREFERENCE_IMPORT: Mutex<()> = Mutex::new(());

fn import_guard() -> std::sync::MutexGuard<'static, ()> {
    PREFERENCE_IMPORT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn apply_terminal_preference_overrides(
    imported: &TerminalPreferences,
    overrides: &TerminalPreferenceOverrides,
) -> TerminalPreferences {
    let mut effective = imported.clone();
    if let Some(font_family) = overrides
        .font_family
        .as_deref()
        .map(str::trim)
        .filter(|family| !family.is_empty())
    {
        effective.font_family = font_family.to_string();
    }
    if let Some(font_size) = overrides
        .font_size
        .filter(|size| size.is_finite() && *size > 0.0 && *size <= 200.0)
    {
        effective.font_size = font_size;
    }
    if let Some(option_as_alt) = overrides.macos_option_as_alt {
        effective.macos_option_as_alt = option_as_alt;
    }
    if let Some(shell) = &overrides.shell {
        let trimmed = shell.trim();
        if trimmed.is_empty() {
            effective.default_shell = None;
        } else {
            effective.default_shell = Some(trimmed.to_string());
        }
    }
    if let Some(scrollback) = overrides
        .scrollback
        .filter(|lines| *lines >= 1_000 && *lines <= 500_000)
    {
        effective.scrollback = scrollback;
    }
    if let Some(compression) = overrides.scrollback_compression {
        effective.scrollback_compression = compression;
    }
    if let Some(persist) = overrides.persist_scrollback_across_reboots {
        effective.persist_scrollback_across_reboots = persist;
    }
    if let Some(scroll_on_output) = overrides.scroll_on_output {
        effective.scroll_on_output = scroll_on_output;
    }
    if let Some(cursor_style) = overrides
        .cursor_style
        .as_deref()
        .filter(|style| matches!(*style, "block" | "bar" | "underline"))
    {
        effective.cursor_style = cursor_style.to_string();
    }
    if let Some(cursor_blink) = overrides.cursor_blink {
        effective.cursor_blink = cursor_blink;
    }
    if let Some(ligatures) = overrides.ligatures {
        effective.ligatures = ligatures;
    }
    if let Some(opacity) = overrides.background_opacity.filter(|o| o.is_finite()) {
        effective.background_opacity = opacity.clamp(0.0, 1.0);
    }
    if let Some(padding) = overrides.padding.filter(|padding| *padding <= 64) {
        effective.window_padding_x = padding;
        effective.window_padding_y = padding;
    }
    effective
}

fn apply_theme_palette_override(
    effective: &mut TerminalPreferences,
    palette: Option<&TerminalThemePaletteOverride>,
) {
    let Some(palette) = palette else {
        return;
    };
    if let Some(bg) = palette
        .background
        .as_deref()
        .map(str::trim)
        .filter(|v| is_valid_hex_color(v))
    {
        effective.theme.background = bg.to_string();
        effective.theme.cursor_accent = bg.to_string();
    }
    if let Some(fg) = palette
        .foreground
        .as_deref()
        .map(str::trim)
        .filter(|v| is_valid_hex_color(v))
    {
        effective.theme.foreground = fg.to_string();
    }
    if let Some(cursor) = palette
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|v| is_valid_hex_color(v))
    {
        effective.theme.cursor = cursor.to_string();
    }
    if let Some(sel) = palette
        .selection_background
        .as_deref()
        .map(str::trim)
        .filter(|v| is_valid_hex_color(v))
    {
        effective.theme.selection_background = sel.to_string();
    }
}

fn rebuild_cache(
    imported: Arc<TerminalPreferences>,
    overrides: TerminalPreferenceOverrides,
    appearance: TerminalAppearance,
    theme_palette: Option<TerminalThemePaletteOverride>,
) -> PreferenceCache {
    let mut effective = apply_terminal_preference_overrides(&imported, &overrides);
    apply_theme_palette_override(&mut effective, theme_palette.as_ref());
    PreferenceCache {
        imported,
        overrides,
        appearance,
        theme_palette,
        effective: Arc::new(effective),
    }
}

fn cache_guard() -> std::sync::MutexGuard<'static, Option<PreferenceCache>> {
    PREFERENCE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Effective terminal preferences: the Ghostty import with local overrides applied.
///
/// Cached because the import shells out to `ghostty +show-config`, while render and input paths
/// read it per frame and per keystroke.
pub fn cached_terminal_preferences() -> Arc<TerminalPreferences> {
    let mut guard = cache_guard();
    let cache = guard.get_or_insert_with(|| {
        rebuild_cache(
            Arc::new(load_terminal_preferences()),
            TerminalPreferenceOverrides::default(),
            TerminalAppearance::default(),
            None,
        )
    });
    Arc::clone(&cache.effective)
}

/// Cached Ghostty import without local overrides applied.
pub fn cached_imported_terminal_preferences() -> Arc<TerminalPreferences> {
    let mut guard = cache_guard();
    let cache = guard.get_or_insert_with(|| {
        rebuild_cache(
            Arc::new(load_terminal_preferences()),
            TerminalPreferenceOverrides::default(),
            TerminalAppearance::default(),
            None,
        )
    });
    Arc::clone(&cache.imported)
}

/// The environment variables the terminal profile in use sets on a new local shell.
pub fn terminal_shell_env() -> BTreeMap<String, String> {
    cache_guard()
        .as_ref()
        .map(|cache| cache.overrides.env.clone())
        .unwrap_or_default()
}

/// Re-reads the Ghostty configuration, preserving the active local overrides and appearance.
///
/// Returns the freshly imported preferences so callers can surface the on-disk state.
pub fn reload_terminal_preferences() -> Arc<TerminalPreferences> {
    let _import = import_guard();
    let appearance = cache_guard()
        .as_ref()
        .map(|cache| cache.appearance)
        .unwrap_or_default();
    let imported = Arc::new(load_terminal_preferences_for(appearance));
    let mut guard = cache_guard();
    let (overrides, appearance, theme_palette) = guard
        .as_ref()
        .map(|cache| {
            (
                cache.overrides.clone(),
                cache.appearance,
                cache.theme_palette.clone(),
            )
        })
        .unwrap_or((TerminalPreferenceOverrides::default(), appearance, None));
    let cache = guard.insert(rebuild_cache(
        imported,
        overrides,
        appearance,
        theme_palette,
    ));
    Arc::clone(&cache.imported)
}

/// Replaces the local overrides layered on top of the Ghostty import.
pub fn set_terminal_preference_overrides(
    overrides: TerminalPreferenceOverrides,
) -> Arc<TerminalPreferences> {
    let mut guard = cache_guard();
    let (imported, appearance, theme_palette) = match guard.take() {
        Some(cache) => (cache.imported, cache.appearance, cache.theme_palette),
        None => (
            Arc::new(load_terminal_preferences()),
            TerminalAppearance::default(),
            None,
        ),
    };
    let cache = guard.insert(rebuild_cache(
        imported,
        overrides,
        appearance,
        theme_palette,
    ));
    Arc::clone(&cache.effective)
}

pub fn set_terminal_theme_palette_override(
    theme_palette: Option<TerminalThemePaletteOverride>,
) -> bool {
    let mut guard = cache_guard();
    if let Some(cache) = guard.as_ref() {
        if cache.theme_palette == theme_palette {
            return false;
        }
    } else if theme_palette.is_none() {
        return false;
    }
    let (imported, overrides, appearance) = match guard.take() {
        Some(cache) => (cache.imported, cache.overrides, cache.appearance),
        None => (
            Arc::new(load_terminal_preferences()),
            TerminalPreferenceOverrides::default(),
            TerminalAppearance::default(),
        ),
    };
    *guard = Some(rebuild_cache(
        imported,
        overrides,
        appearance,
        theme_palette,
    ));
    true
}

/// Appearance the cached terminal theme currently resolves for (Dark until one is pushed).
pub fn terminal_appearance() -> TerminalAppearance {
    cache_guard()
        .as_ref()
        .map(|cache| cache.appearance)
        .unwrap_or_default()
}

/// Records the resolved app appearance and re-imports the theme for it.
///
/// Returns true only when the effective appearance changed; an unchanged appearance leaves the
/// cache untouched. Reads the Ghostty config from disk on change, so callers on async runtimes
/// must run it through `ferryx_foundation::blocking::run_blocking`.
pub fn set_terminal_appearance(appearance: TerminalAppearance) -> bool {
    // Import under the import lock (never under the cache lock) so an older disk read
    // cannot win, without blocking per-frame and per-keystroke cache readers.
    let _import = import_guard();
    let current = cache_guard()
        .as_ref()
        .map(|cache| cache.appearance)
        .unwrap_or_default();
    if current == appearance {
        return false;
    }
    let imported = Arc::new(load_terminal_preferences_for(appearance));
    let mut guard = cache_guard();
    let (overrides, theme_palette) = guard
        .as_ref()
        .map(|cache| (cache.overrides.clone(), cache.theme_palette.clone()))
        .unwrap_or((TerminalPreferenceOverrides::default(), None));
    *guard = Some(rebuild_cache(
        imported,
        overrides,
        appearance,
        theme_palette,
    ));
    true
}

pub fn terminal_preference_overrides() -> TerminalPreferenceOverrides {
    cache_guard()
        .as_ref()
        .map(|cache| cache.overrides.clone())
        .unwrap_or_default()
}

/// Serializes tests, across modules, that mutate the process-wide preference cache.
#[cfg(any(test, feature = "test-support"))]
pub fn preference_cache_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());
    CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache_test_lock() -> std::sync::MutexGuard<'static, ()> {
        preference_cache_test_lock()
    }

    #[test]
    fn palette_reset_restores_imported_ghostty_background_and_other_overrides() {
        let _lock = cache_test_lock();
        let previous = cache_guard().take();
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        fs::write(&config, "background = #123456\nforeground = #abcdef\n").unwrap();
        let imported = Arc::new(load_terminal_preferences_from_path_for(
            &config,
            TerminalAppearance::Dark,
        ));
        *cache_guard() = Some(rebuild_cache(
            imported,
            TerminalPreferenceOverrides {
                font_size: Some(19.0),
                ..Default::default()
            },
            TerminalAppearance::Dark,
            None,
        ));
        let palette = TerminalThemePaletteOverride {
            background: Some("#654321".to_string()),
            ..Default::default()
        };
        assert!(set_terminal_theme_palette_override(Some(palette.clone())));
        assert!(!set_terminal_theme_palette_override(Some(palette)));
        assert_eq!(cached_terminal_preferences().theme.background, "#654321");
        assert!(set_terminal_theme_palette_override(None));
        assert!(!set_terminal_theme_palette_override(None));
        let restored = cached_terminal_preferences();
        assert_eq!(restored.theme.background, "#123456");
        assert_eq!(restored.theme.foreground, "#abcdef");
        assert_eq!(restored.font_size, 19.0);
        *cache_guard() = previous;
    }

    #[test]
    fn light_dark_pair_resolves_per_appearance() {
        for raw in [
            "light:Bright Day,dark:Deep Night",
            "dark:Deep Night,light:Bright Day",
        ] {
            assert_eq!(
                theme_name_for_appearance(raw, TerminalAppearance::Light).as_deref(),
                Some("Bright Day"),
                "light appearance of {raw:?}"
            );
            assert_eq!(
                theme_name_for_appearance(raw, TerminalAppearance::Dark).as_deref(),
                Some("Deep Night"),
                "dark appearance of {raw:?}"
            );
        }

        // A single-sided pair applies to both appearances; a plain name is only trimmed.
        for appearance in [TerminalAppearance::Light, TerminalAppearance::Dark] {
            for (raw, expected) in [
                ("dark:Deep Night", Some("Deep Night")),
                ("light:Bright Day", Some("Bright Day")),
                ("  tokyonight  ", Some("tokyonight")),
                ("   ", None),
            ] {
                assert_eq!(
                    theme_name_for_appearance(raw, appearance).as_deref(),
                    expected,
                    "{appearance:?} appearance of {raw:?}"
                );
            }
        }
        assert_eq!(TerminalAppearance::default(), TerminalAppearance::Dark);
    }

    #[test]
    fn light_appearance_without_a_declared_theme_uses_the_light_palette() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("absent-config");
        let light = load_terminal_preferences_from_path_for(&missing, TerminalAppearance::Light);
        let dark = load_terminal_preferences_from_path_for(&missing, TerminalAppearance::Dark);
        assert_eq!(light.theme, TerminalThemeColors::light());
        assert_eq!(dark.theme, TerminalThemeColors::default());

        let fonts_only = temp.path().join("fonts-only");
        fs::write(&fonts_only, "font-size = 14\n").expect("write config");
        let light = load_terminal_preferences_from_path_for(&fonts_only, TerminalAppearance::Light);
        assert_eq!(light.theme.background, "#fafafa");
        assert_eq!(light.font_size, 14.0);

        // A declared background is the user's choice and is kept under both appearances.
        let declared = temp.path().join("declared");
        fs::write(&declared, "background = #101010\n").expect("write config");
        let light = load_terminal_preferences_from_path_for(&declared, TerminalAppearance::Light);
        assert_eq!(light.theme.background, "#101010");
    }

    #[test]
    fn set_terminal_appearance_reports_only_real_changes() {
        let _lock = cache_test_lock();
        set_terminal_appearance(TerminalAppearance::Dark);
        assert!(!set_terminal_appearance(TerminalAppearance::Dark));
        assert!(set_terminal_appearance(TerminalAppearance::Light));
        assert!(!set_terminal_appearance(TerminalAppearance::Light));
        assert_eq!(terminal_appearance(), TerminalAppearance::Light);
        assert!(set_terminal_appearance(TerminalAppearance::Dark));
        assert_eq!(terminal_appearance(), TerminalAppearance::Dark);
    }

    #[test]
    fn reload_keeps_the_pushed_appearance() {
        let _lock = cache_test_lock();
        set_terminal_appearance(TerminalAppearance::Light);
        reload_terminal_preferences();
        assert_eq!(terminal_appearance(), TerminalAppearance::Light);
        set_terminal_preference_overrides(TerminalPreferenceOverrides::default());
        assert_eq!(terminal_appearance(), TerminalAppearance::Light);
        assert!(set_terminal_appearance(TerminalAppearance::Dark));
    }

    #[test]
    fn the_profile_environment_survives_a_reload_and_ends_with_the_profile() {
        let _lock = cache_test_lock();
        let env: BTreeMap<String, String> = [("EDITOR".to_string(), "vim".to_string())].into();
        set_terminal_preference_overrides(TerminalPreferenceOverrides {
            env: env.clone(),
            ..Default::default()
        });
        reload_terminal_preferences();
        assert_eq!(terminal_shell_env(), env);
        set_terminal_preference_overrides(TerminalPreferenceOverrides::default());
        assert!(terminal_shell_env().is_empty());
    }

    #[test]
    fn test_empty_font_family_resets_list() {
        let config_str =
            "font-family = \"MesloLGS NF\"\nfont-family =\nfont-family = \"Fira Code\"";
        let parsed = parse_ghostty_config(config_str).unwrap();
        assert_eq!(parsed.font_family.as_deref(), Some("Fira Code, monospace"));
    }

    #[test]
    fn test_palette_hex_and_256_colors() {
        let config_str = "palette = 0x01=#ff0000\npalette = 16=#0000ff\npalette = 255=#ffffff";
        let parsed = parse_ghostty_config(config_str).unwrap();
        assert_eq!(parsed.palette.get(&1), Some(&"#ff0000".to_string()));
        assert_eq!(parsed.palette.get(&16), Some(&"#0000ff".to_string()));
        assert_eq!(parsed.palette.get(&255), Some(&"#ffffff".to_string()));

        let mut prefs_config = GhosttyTerminalConfig::default();
        prefs_config.palette.insert(1, "#ff0000".to_string());
        for idx in 16u8..=255u8 {
            prefs_config.palette.insert(idx, format!("#color_{}", idx));
        }
        let prefs = TerminalPreferences::imported(prefs_config, PathBuf::from("test"));
        assert_eq!(prefs.theme.extended_ansi.len(), 240);
        assert_eq!(prefs.theme.extended_ansi[0], "#color_16");
        assert_eq!(prefs.theme.palette_overrides.len(), 241);
        assert_eq!(prefs.theme.palette_overrides[0], (1, "#ff0000".to_string()));
        assert_eq!(
            prefs.theme.palette_overrides[1],
            (16, "#color_16".to_string())
        );
        assert_eq!(
            prefs.theme.palette_overrides[240],
            (255, "#color_255".to_string())
        );
    }

    #[test]
    fn test_find_ghostty_binary_on_path_and_theme_candidates() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = temp_dir.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("create bin dir");
        let ghostty_bin = bin_dir.join(if cfg!(windows) {
            "ghostty.exe"
        } else {
            "ghostty"
        });
        fs::write(&ghostty_bin, b"#!/bin/sh\nexit 0\n").expect("write ghostty bin");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&ghostty_bin).expect("metadata").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&ghostty_bin, perms).expect("set permissions");
        }

        // PATH is passed in, never set: a process-wide PATH swap makes every parallel test that
        // spawns git or a shell fail to find it.
        let path_var = env::join_paths([bin_dir.as_path()]).expect("path value");
        let found = find_ghostty_binary_in(&path_var);
        assert_eq!(found, Some(ghostty_bin.clone()));

        let candidates = ghostty_bin_theme_candidates(&ghostty_bin, "tokyonight");
        let expected_bundle = bin_dir
            .join("..")
            .join("ghostty")
            .join("themes")
            .join("tokyonight");
        let expected_share = bin_dir
            .join("..")
            .join("share")
            .join("ghostty")
            .join("themes")
            .join("tokyonight");

        assert!(
            candidates.contains(&expected_bundle),
            "candidates {candidates:?} should contain {expected_bundle:?}"
        );
        assert!(
            candidates.contains(&expected_share),
            "candidates {candidates:?} should contain {expected_share:?}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&ghostty_bin).expect("metadata").permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&ghostty_bin, perms).expect("set permissions");
            assert_eq!(find_ghostty_binary_in(&path_var), None);
        }
    }

    #[test]
    fn test_ghostty_candidates_include_windows_roots() {
        // Windows defines neither HOME nor XDG_CONFIG_HOME: Ghostty keeps its config under
        // %LOCALAPPDATA%\ghostty there, with %APPDATA% as the secondary convention.
        let local_app_data = PathBuf::from(r"C:\Users\ferryx\AppData\Local");
        let app_data = PathBuf::from(r"C:\Users\ferryx\AppData\Roaming");
        let roots = GhosttyEnvRoots {
            home: None,
            xdg_config_home: None,
            local_app_data: Some(local_app_data.clone()),
            app_data: Some(app_data.clone()),
        };

        let config_dirs = roots.config_dirs();
        assert_eq!(
            config_dirs,
            vec![local_app_data.join("ghostty"), app_data.join("ghostty")]
        );
        assert!(
            config_dirs[0]
                .to_string_lossy()
                .starts_with(r"C:\Users\ferryx\AppData\Local"),
            "candidate {:?} should be a Windows-shaped path",
            config_dirs[0]
        );

        let config_candidates = config_candidates_from_roots(&roots);
        for expected in [
            local_app_data.join("ghostty").join("config.ghostty"),
            local_app_data.join("ghostty").join("config"),
        ] {
            assert!(
                config_candidates.contains(&expected),
                "candidates {config_candidates:?} should contain {expected:?}"
            );
        }

        let theme_candidates = theme_candidates_from_roots(&roots, "tokyonight");
        let expected_theme = local_app_data
            .join("ghostty")
            .join("themes")
            .join("tokyonight");
        assert!(
            theme_candidates.contains(&expected_theme),
            "candidates {theme_candidates:?} should contain {expected_theme:?}"
        );

        // A unix root keeps resolving through the same helper, with XDG_CONFIG_HOME first.
        let unix_roots = GhosttyEnvRoots {
            home: Some(PathBuf::from("/home/ferryx")),
            xdg_config_home: Some(PathBuf::from("/home/ferryx/.config")),
            local_app_data: None,
            app_data: None,
        };
        assert_eq!(
            unix_roots.config_dirs(),
            vec![
                PathBuf::from("/home/ferryx/.config").join("ghostty"),
                PathBuf::from("/home/ferryx")
                    .join(".config")
                    .join("ghostty"),
            ]
        );
    }

    #[test]
    fn test_apply_terminal_preference_overrides_shell() {
        let base = TerminalPreferences::defaults(TerminalPreferencesStatus::Absent, None);
        assert_eq!(base.default_shell, None);

        let overrides = TerminalPreferenceOverrides {
            shell: Some("pwsh".to_string()),
            ..Default::default()
        };
        let effective = apply_terminal_preference_overrides(&base, &overrides);
        assert_eq!(effective.default_shell.as_deref(), Some("pwsh"));

        let empty_overrides = TerminalPreferenceOverrides {
            shell: Some("   ".to_string()),
            ..Default::default()
        };
        let effective_empty = apply_terminal_preference_overrides(&base, &empty_overrides);
        assert_eq!(effective_empty.default_shell, None);
    }

    #[test]
    fn test_scrollback_parsing_and_overrides() {
        let config_text = r#"
font-family = "Fira Code"
scrollback-limit-lines = 25000
"#;
        let config = parse_ghostty_config(config_text).expect("parse config");
        assert_eq!(config.scrollback_limit, Some(25_000));

        let imported = TerminalPreferences::imported(config, PathBuf::from("/tmp/config"));
        assert_eq!(imported.scrollback, 25_000);

        let overrides = TerminalPreferenceOverrides {
            scrollback: Some(50_000),
            ..Default::default()
        };
        let effective = apply_terminal_preference_overrides(&imported, &overrides);
        assert_eq!(effective.scrollback, 50_000);
    }

    #[test]
    fn scrollback_compression_follows_ghostty_config_and_local_override() {
        let defaults = TerminalPreferences::defaults(TerminalPreferencesStatus::Absent, None);
        assert!(defaults.scrollback_compression);

        let absent = parse_ghostty_config("font-size = 14\n").expect("parse config");
        assert_eq!(absent.scrollback_compression, None);
        let imported = TerminalPreferences::imported(absent, PathBuf::from("/tmp/config"));
        assert!(
            imported.scrollback_compression,
            "Ghostty defaults compression to true"
        );

        let off = parse_ghostty_config("scrollback-compression = false\n").expect("parse config");
        assert_eq!(off.scrollback_compression, Some(false));
        let imported_off = TerminalPreferences::imported(off, PathBuf::from("/tmp/config"));
        assert!(!imported_off.scrollback_compression);

        let on = parse_ghostty_config("scrollback-compression = true\n").expect("parse config");
        assert_eq!(on.scrollback_compression, Some(true));

        let overridden = apply_terminal_preference_overrides(
            &imported_off,
            &TerminalPreferenceOverrides {
                scrollback_compression: Some(true),
                ..Default::default()
            },
        );
        assert!(overridden.scrollback_compression);
        let followed = apply_terminal_preference_overrides(
            &imported_off,
            &TerminalPreferenceOverrides::default(),
        );
        assert!(!followed.scrollback_compression);
    }

    #[test]
    fn output_moves_a_scrolled_up_viewport_only_with_the_local_override() {
        let imported = TerminalPreferences::imported(
            parse_ghostty_config("font-size = 14\n").expect("parse config"),
            PathBuf::from("/tmp/config"),
        );
        assert!(!imported.scroll_on_output);
        let overridden = apply_terminal_preference_overrides(
            &imported,
            &TerminalPreferenceOverrides {
                scroll_on_output: Some(true),
                ..Default::default()
            },
        );
        assert!(overridden.scroll_on_output);
    }

    #[test]
    fn appearance_overrides_reach_effective_preferences_and_warning_survives() {
        let config =
            parse_ghostty_config("font-size = 14\ncursor-style = beam\nwindow-padding-x = 4,8\n")
                .expect("parse config");
        let imported = TerminalPreferences::imported(config, PathBuf::from("/tmp/config"));
        assert_eq!(
            imported.unsupported_ghostty_keys,
            vec!["cursor-style", "window-padding-x"]
        );

        let overrides = TerminalPreferenceOverrides {
            cursor_style: Some("bar".to_string()),
            cursor_blink: Some(true),
            ligatures: Some(true),
            padding: Some(12),
            background_opacity: Some(0.75),
            ..Default::default()
        };
        let effective = apply_terminal_preference_overrides(&imported, &overrides);
        assert_eq!(effective.cursor_style, "bar");
        assert!(effective.cursor_blink);
        assert!(effective.ligatures);
        assert_eq!(effective.window_padding_x, 12);
        assert_eq!(effective.window_padding_y, 12);
        assert!((effective.background_opacity - 0.75).abs() < f32::EPSILON);
        assert_eq!(
            effective.unsupported_ghostty_keys,
            vec!["cursor-style", "window-padding-x"],
            "overrides must not hide the unhonored-key warning"
        );

        // Out-of-range padding is refused instead of shrinking the grid to nothing.
        let refused = apply_terminal_preference_overrides(
            &imported,
            &TerminalPreferenceOverrides {
                padding: Some(256),
                ..Default::default()
            },
        );
        assert_eq!(refused.window_padding_x, imported.window_padding_x);
        assert_eq!(refused.window_padding_y, imported.window_padding_y);
    }

    #[test]
    fn scrollback_compression_defaults_on_for_preferences_saved_before_the_field() {
        let mut value = serde_json::to_value(TerminalPreferences::defaults(
            TerminalPreferencesStatus::Absent,
            None,
        ))
        .unwrap();
        assert_eq!(value["scrollbackCompression"], serde_json::json!(true));
        value
            .as_object_mut()
            .unwrap()
            .remove("scrollbackCompression");
        let restored: TerminalPreferences = serde_json::from_value(value).unwrap();
        assert!(restored.scrollback_compression);
    }

    #[test]
    fn default_scrollback_is_fifty_thousand_lines_and_explicit_values_are_kept() {
        assert_eq!(DEFAULT_SCROLLBACK_LINES, 50_000);
        let defaults = TerminalPreferences::defaults(TerminalPreferencesStatus::Absent, None);
        assert_eq!(defaults.scrollback, 50_000);
        let absent = parse_ghostty_config("font-size = 14\n").expect("parse config");
        let imported = TerminalPreferences::imported(absent, PathBuf::from("/tmp/config"));
        assert_eq!(imported.scrollback, 50_000);
        let saved = parse_ghostty_config("scrollback-limit = 10000\n").expect("parse config");
        let imported_saved = TerminalPreferences::imported(saved, PathBuf::from("/tmp/config"));
        assert_eq!(
            imported_saved.scrollback, 10000,
            "an explicit 10000 survives the default change"
        );
    }

    #[test]
    fn scrollback_budget_env_strings_are_validated_and_fall_back() {
        let defaults = (DEFAULT_SCROLLBACK_BUDGET_BYTES, MIN_SESSION_HISTORY_BYTES);

        // Both overrides well formed: used verbatim, and the admission limit follows them.
        assert_eq!(
            scrollback_budget_from((Some("268435456"), Some("33554432"))),
            (256 * 1024 * 1024, 32 * 1024 * 1024)
        );

        // Unusable pairs: a zero budget, a floor at or below libghostty's default, and a floor
        // above the budget.
        for (raw, expected) in [
            // A zero budget is never a budget.
            ((Some("0"), Some("33554432")), defaults),
            // A floor at the libghostty default restores the pruning the budget exists to stop.
            ((Some("268435456"), Some("10000")), defaults),
            // A floor larger than the budget admits nothing.
            ((Some("268435456"), Some("536870912")), defaults),
        ] {
            assert_eq!(
                scrollback_budget_from(raw),
                expected,
                "{raw:?} is unusable and must fall back"
            );
        }

        // A side that does not parse (or is blank) keeps the compiled-in default for that side
        // only; the pair is then judged as a whole.
        assert_eq!(
            scrollback_budget_from((Some("not-a-number"), Some("33554432"))),
            (DEFAULT_SCROLLBACK_BUDGET_BYTES, 32 * 1024 * 1024)
        );
        assert_eq!(
            scrollback_budget_from((Some("268435456"), Some("  "))),
            (256 * 1024 * 1024, MIN_SESSION_HISTORY_BYTES)
        );
        // A negative budget does not parse as `usize`, so it is the default rather than zero.
        assert_eq!(
            scrollback_budget_from((Some("-1"), Some("33554432"))),
            (DEFAULT_SCROLLBACK_BUDGET_BYTES, 32 * 1024 * 1024)
        );

        // An absent override keeps the compiled-in default for that side only.
        assert_eq!(
            scrollback_budget_from((Some("268435456"), None)),
            (256 * 1024 * 1024, MIN_SESSION_HISTORY_BYTES)
        );
        assert_eq!(
            scrollback_budget_from((None, Some("33554432"))),
            (DEFAULT_SCROLLBACK_BUDGET_BYTES, 32 * 1024 * 1024)
        );
        assert_eq!(scrollback_budget_from((None, None)), defaults);
    }

    #[test]
    fn max_session_history_override_is_validated_like_the_floor() {
        assert_eq!(max_session_history_from(None), MAX_SESSION_HISTORY_BYTES);
        assert_eq!(max_session_history_from(Some("33554432")), 32 * 1024 * 1024);
        assert_eq!(
            max_session_history_from(Some(" 134217728 ")),
            128 * 1024 * 1024
        );
        for unusable in ["", "x", "-1", "0", "10000"] {
            assert_eq!(
                max_session_history_from(Some(unusable)),
                MAX_SESSION_HISTORY_BYTES,
                "{unusable:?} must fall back to the default cap"
            );
        }
    }

    #[test]
    fn validated_scrollback_budget_applies_the_same_rule_as_the_env_parser() {
        // The parsed-pair entry point and the env parser must never disagree: a hub built through
        // one and a log line printed through the other would otherwise name different limits.
        let defaults = (DEFAULT_SCROLLBACK_BUDGET_BYTES, MIN_SESSION_HISTORY_BYTES);
        assert_eq!(
            validated_scrollback_budget(0, MIN_SESSION_HISTORY_BYTES),
            defaults
        );
        assert_eq!(
            validated_scrollback_budget(
                DEFAULT_SCROLLBACK_BUDGET_BYTES,
                LIBGHOSTTY_DEFAULT_SCROLLBACK_BYTES
            ),
            defaults
        );
        assert_eq!(
            validated_scrollback_budget(MIN_SESSION_HISTORY_BYTES, MIN_SESSION_HISTORY_BYTES + 1),
            defaults,
            "a floor above the budget is unusable"
        );

        // Usable pairs are kept exactly, including the tightest legal one.
        let tight = (MIN_SESSION_HISTORY_BYTES + 1, MIN_SESSION_HISTORY_BYTES + 1);
        assert_eq!(validated_scrollback_budget(tight.0, tight.1), tight);
        let deployment = (256usize * 1024 * 1024, 32usize * 1024 * 1024);
        let budget_text = deployment.0.to_string();
        let min_text = deployment.1.to_string();
        assert_eq!(
            scrollback_budget_from((Some(budget_text.as_str()), Some(min_text.as_str()))),
            validated_scrollback_budget(deployment.0, deployment.1)
        );
    }
}

#[cfg(test)]
mod memory_budget_tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn the_default_budget_is_five_percent_of_memory_within_its_bounds() {
        // A 16 GB laptop: 5 % is 819 MiB instead of the fixed 1.5 GiB.
        let (budget, min) = default_scrollback_budget(Some(16 * GIB));
        assert_eq!(budget, (16 * GIB / 100 * 5) as usize);
        assert!(budget < DEFAULT_SCROLLBACK_BUDGET_BYTES);
        // Large machines keep the old ceiling, small ones the floor.
        assert_eq!(
            default_scrollback_budget(Some(64 * GIB)).0,
            DEFAULT_SCROLLBACK_BUDGET_BYTES
        );
        assert_eq!(
            default_scrollback_budget(Some(2 * GIB)).0,
            MIN_DEFAULT_SCROLLBACK_BUDGET_BYTES
        );
        // An unreadable size keeps the fixed pair.
        let fixed = (DEFAULT_SCROLLBACK_BUDGET_BYTES, MIN_SESSION_HISTORY_BYTES);
        assert_eq!(default_scrollback_budget(None), fixed);
        assert_eq!(default_scrollback_budget(Some(0)), fixed);
        assert!(min > LIBGHOSTTY_DEFAULT_SCROLLBACK_BYTES);
    }

    #[test]
    fn a_smaller_budget_trims_history_and_never_admits_fewer_sessions() {
        for memory in [2 * GIB, 8 * GIB, 16 * GIB, 32 * GIB, 64 * GIB, 512 * GIB] {
            let (budget, min) = default_scrollback_budget(Some(memory));
            assert!(
                budget / min >= MAX_CONCURRENT_SESSIONS,
                "{memory} bytes of memory admits {} sessions",
                budget / min
            );
            assert!(min <= MIN_SESSION_HISTORY_BYTES);
            assert_eq!(validated_scrollback_budget(budget, min), (budget, min));
        }
    }

    #[test]
    fn an_override_replaces_only_its_own_side_of_the_memory_default() {
        let memory_default = default_scrollback_budget(Some(16 * GIB));
        assert_eq!(
            scrollback_budget_with_default((None, None), memory_default),
            memory_default
        );
        assert_eq!(
            scrollback_budget_with_default((Some("268435456"), None), memory_default),
            (256 * 1024 * 1024, memory_default.1)
        );
    }
}

#[cfg(test)]
mod saved_preferences_tests {
    use super::*;

    #[test]
    fn saved_preferences_without_scrollback_load_the_new_default() {
        let mut value = serde_json::to_value(TerminalPreferences::defaults(
            TerminalPreferencesStatus::Absent,
            None,
        ))
        .unwrap();
        value.as_object_mut().unwrap().remove("scrollback");
        let restored: TerminalPreferences = serde_json::from_value(value).unwrap();
        assert_eq!(restored.scrollback, DEFAULT_SCROLLBACK_LINES);
    }

    #[test]
    fn persist_scrollback_across_reboots_defaults_on_and_honors_override() {
        let defaults = TerminalPreferences::defaults(TerminalPreferencesStatus::Absent, None);
        assert!(defaults.persist_scrollback_across_reboots);

        let disabled = apply_terminal_preference_overrides(
            &defaults,
            &TerminalPreferenceOverrides {
                persist_scrollback_across_reboots: Some(false),
                ..Default::default()
            },
        );
        assert!(!disabled.persist_scrollback_across_reboots);

        let mut value = serde_json::to_value(&defaults).unwrap();
        assert_eq!(
            value["persistScrollbackAcrossReboots"],
            serde_json::json!(true)
        );
        value
            .as_object_mut()
            .unwrap()
            .remove("persistScrollbackAcrossReboots");
        let restored: TerminalPreferences = serde_json::from_value(value).unwrap();
        assert!(restored.persist_scrollback_across_reboots);
    }
}
