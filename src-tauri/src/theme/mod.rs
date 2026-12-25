use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_THEME_FILE_BYTES: u64 = 616 * 1024;
pub const MAX_BACKGROUND_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

pub const BUILT_IN_THEME_IDS: &[&str] = &[
    "system", "light", "dark", "t3-chat", "grove", "ocean", "ember", "iris",
];

pub const RESERVED_PUBLISH_IDS: &[&str] = &[
    "system",
    "light",
    "dark",
    "t3-chat",
    "grove",
    "ocean",
    "ember",
    "iris",
    "t3-chat-dark",
    "t3-grove",
    "t3-ocean",
    "t3-ember",
    "t3-iris",
    "charcoal",
    "t3-code",
];

pub const THEME_COLOR_ROLES: &[&str] = &[
    "canvas",
    "chrome",
    "toolbar",
    "toolbarForeground",
    "toolbarBorder",
    "toolbarControl",
    "toolbarControlForeground",
    "toolbarControlHover",
    "surface",
    "surfaceRaised",
    "surfaceOverlay",
    "text",
    "textMuted",
    "border",
    "input",
    "focus",
    "accent",
    "accentForeground",
    "secondary",
    "secondaryForeground",
    "muted",
    "mutedForeground",
    "placeholder",
    "secondaryLabel",
    "iconMuted",
    "error",
    "errorForeground",
    "errorSurface",
    "warning",
    "warningForeground",
    "warningSurface",
    "update",
    "updateForeground",
    "updateSurface",
    "accentSurface",
    "accentSurfaceForeground",
    "messageSurface",
    "messageForeground",
    "messageAction",
    "messageActionForeground",
    "messageActionHover",
    "codeBackground",
    "codeForeground",
    "searchMatchBackground",
    "searchMatchForeground",
    "searchMatchActiveBackground",
    "searchMatchActiveForeground",
    "sidebar",
    "sidebarForeground",
    "sidebarMutedForeground",
    "sidebarControlSurface",
    "sidebarRowHover",
    "sidebarRowActive",
    "sidebarRowSelected",
    "sidebarBorder",
    "terminalBackground",
    "terminalForeground",
    "terminalCursor",
    "terminalSelection",
    "terminalScrollbar",
    "terminalScrollbarHover",
];

pub const THEME_GUIDE: &str = concat!(
    "Themes restyle Ferryx on desktop and web/mobile.\n\n",
    "Formats accepted by `ferryx-cli theme set <file.json>`:\n",
    "1. T3 Code shorthand: {\"name\":\"Nightfall\",\"appearance\":\"dark\",\"canvas\":\"#1a1b26\",\"accent\":\"#7aa2f7\",\"colors\":{...},\"css\":\"...\"}\n",
    "2. T3 Code v1: {\"version\":1,\"id\":\"nightfall\",\"name\":\"Nightfall\",\"appearance\":\"dark\",\"colors\":{...},\"variants\":{...},\"css\":\"...\"}\n",
    "Legacy Ferryx base/tokens documents already on disk remain readable.\n\n",
    "CSS: `css` applies after the app's styles. Use `.dark` or `:root:not(.dark)` for one appearance.\n",
    "Remote fetches (@import, image-set(), non-data:/#id url()) are stripped at runtime.\n",
    "Background image: place `<themeId>.jpg`, `<themeId>.png`, or `<themeId>.webp` (<= 16 MB) beside `<themeId>.json`, then reference `var(--theme-background-image)` in CSS.\n\n",
    "Stable selectors:\n",
    "- [data-slot=\"sidebar\"]: app sidebar\n",
    "- [data-slot=\"sidebar-inner\"]: sidebar content\n",
    "- [data-thread-item]: sidebar thread row\n",
    "- [data-slot=\"project-monogram\"]: project icon\n",
    "- [data-chat-header]: chat header\n",
    "- [data-workspace-area=\"conversation\"]: chat area, behind the messages\n",
    "- .messages-timeline-scroll: messages scroll area\n",
    "- [data-timeline-row-kind]: timeline row\n",
    "- [data-message-role=\"user\"]: user message row\n",
    "- [data-user-message-bubble]: user message bubble\n",
    "- [data-message-role=\"assistant\"]: assistant message row\n",
    "- .chat-markdown: assistant markdown\n",
    "- .chat-markdown-codeblock: markdown code block\n",
    "- [data-chat-composer-form]: chat composer form\n",
    "- [data-slot=\"composer-host\"]: composer surface\n",
    "- .composer-tiptap: composer editor\n",
    "- [data-settings-page-scroll]: settings scroll area\n",
    "- [data-slot=\"button\"]: button\n",
    "- [data-slot=\"input\"]: text input\n",
    "- [data-slot=\"switch\"]: switch\n",
    "- [data-slot=\"select-trigger\"]: select trigger\n",
    "- [data-slot=\"dialog-popup\"]: dialog surface\n",
    "- [data-slot=\"popover-popup\"]: popover surface\n",
    "- [data-slot=\"menu-popup\"]: menu surface\n",
    "\n",
    "Undo: run `ferryx-cli theme set dark` or `ferryx-cli theme clear`.\n"
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentThemeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_theme_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_appearance: Option<String>,
    #[serde(default)]
    pub revision: u64,
}

impl Default for EnvironmentThemeSettings {
    fn default() -> Self {
        Self {
            default_theme_id: None,
            default_appearance: None,
            revision: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedThemeEntry {
    pub id: String,
    pub name: String,
    pub appearance: String,
    pub has_css: bool,
    pub has_background: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_revision: Option<String>,
    pub document: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentThemesSnapshot {
    pub themes_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_theme_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_appearance: Option<String>,
    pub revision: u64,
    pub themes: Vec<PublishedThemeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeBackgroundAsset {
    pub path: PathBuf,
    pub mime_type: &'static str,
    pub revision: String,
}

pub fn default_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRYX_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
    {
        return PathBuf::from(home).join(".ferryx");
    }
    std::env::temp_dir().join("ferryx")
}

pub fn default_themes_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRYX_THEMES_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    default_data_dir().join("themes")
}

pub fn default_theme_settings_path() -> PathBuf {
    default_data_dir().join("theme-settings.json")
}

pub fn is_valid_theme_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 48 {
        return false;
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

pub fn is_reserved_publish_id(id: &str) -> bool {
    RESERVED_PUBLISH_IDS.contains(&id)
}

pub fn is_built_in_theme_id(id: &str) -> bool {
    BUILT_IN_THEME_IDS.contains(&id)
}
pub fn is_valid_appearance(value: &str) -> bool {
    matches!(value, "light" | "dark" | "system")
}

pub fn derive_theme_id_from_str(input: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in input.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            slug.push(lower);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').chars().take(48).collect::<String>();
    if !trimmed.is_empty() {
        trimmed
    } else {
        "custom-theme".to_string()
    }
}

fn validate_theme_json_value(
    value: &Value,
    legacy_read: bool,
) -> Result<(String, String, bool), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "Theme file must contain a JSON object.".to_string())?;
    let name_limit = if legacy_read { 64 } else { 48 };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.encode_utf16().count() <= name_limit)
        .ok_or_else(|| {
            format!("Theme file requires a non-empty `name` (<= {name_limit} UTF-16 units).")
        })?
        .to_string();

    let appearance = obj
        .get("appearance")
        .or_else(|| if legacy_read { obj.get("base") } else { None })
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "light" | "dark"))
        .ok_or_else(|| {
            "Theme file requires `appearance` (or `base`) set to \"light\" or \"dark\".".to_string()
        })?
        .to_string();

    let legacy = legacy_read && !obj.contains_key("appearance") && obj.contains_key("tokens");
    let shorthand = !obj.contains_key("version")
        && obj.get("canvas").and_then(Value::as_str).is_some()
        && obj.get("accent").and_then(Value::as_str).is_some();
    if !legacy && !shorthand && obj.get("version").and_then(Value::as_f64) != Some(1.0) {
        return Err("Theme file requires version 1 or canvas/accent shorthand.".to_string());
    }
    let has_colors = obj.get("colors").and_then(Value::as_object).is_some()
        || (legacy && obj.get("tokens").and_then(Value::as_object).is_some())
        || (obj.get("canvas").and_then(Value::as_str).is_some()
            && obj.get("accent").and_then(Value::as_str).is_some());
    if !has_colors {
        return Err(
            "Theme file must provide `colors`, `tokens`, or both `canvas` and `accent`."
                .to_string(),
        );
    }

    if !legacy {
        if let Some(colors) = obj.get("colors") {
            validate_color_roles(colors)?;
            if !shorthand && colors.as_object().is_some_and(|map| map.is_empty()) {
                return Err("Theme colors must contain at least one role.".to_string());
            }
        } else if !shorthand {
            return Err("Theme file requires colors.".to_string());
        }
        if let Some(variants) = obj.get("variants") {
            let variants = variants
                .as_object()
                .ok_or("Theme variants must be an object.")?;
            for (mode, colors) in variants {
                if !matches!(mode.as_str(), "light" | "dark") || mode == &appearance {
                    return Err("Theme variants must target the opposite appearance.".to_string());
                }
                validate_color_roles(colors)?;
                if colors.as_object().is_some_and(|map| map.is_empty()) {
                    return Err(format!(
                        "Theme variant `{mode}` must contain at least one role."
                    ));
                }
            }
        }
    }
    if let Some(css) = obj.get("css") {
        let css = css.as_str().ok_or("Theme CSS must be text.")?;
        // Applies on both paths: the JS consumer drops any app-scope document over 100,000
        // UTF-16 units, so a longer file must never be advertised as loadable.
        if css.encode_utf16().count() > 100_000 {
            return Err("Theme CSS exceeds 100,000 UTF-16 units.".to_string());
        }
    }

    let has_css = obj
        .get("css")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    Ok((name, appearance, has_css))
}

/// CSS named colors accepted by the JS parser (ui/src/lib/themeDocument.ts NAMED_COLORS).
/// Kept in sync so the Rust publish gate is never looser than the JS consume gate.
const NAMED_CSS_COLORS: &[&str] = &[
    "aliceblue",
    "antiquewhite",
    "aqua",
    "aquamarine",
    "azure",
    "beige",
    "bisque",
    "black",
    "blanchedalmond",
    "blue",
    "blueviolet",
    "brown",
    "burlywood",
    "cadetblue",
    "chartreuse",
    "chocolate",
    "coral",
    "cornflowerblue",
    "cornsilk",
    "crimson",
    "cyan",
    "darkblue",
    "darkcyan",
    "darkgoldenrod",
    "darkgray",
    "darkgreen",
    "darkgrey",
    "darkkhaki",
    "darkmagenta",
    "darkolivegreen",
    "darkorange",
    "darkorchid",
    "darkred",
    "darksalmon",
    "darkseagreen",
    "darkslateblue",
    "darkslategray",
    "darkslategrey",
    "darkturquoise",
    "darkviolet",
    "deeppink",
    "deepskyblue",
    "dimgray",
    "dimgrey",
    "dodgerblue",
    "firebrick",
    "floralwhite",
    "forestgreen",
    "fuchsia",
    "gainsboro",
    "ghostwhite",
    "gold",
    "goldenrod",
    "gray",
    "green",
    "greenyellow",
    "grey",
    "honeydew",
    "hotpink",
    "indianred",
    "indigo",
    "ivory",
    "khaki",
    "lavender",
    "lavenderblush",
    "lawngreen",
    "lemonchiffon",
    "lightblue",
    "lightcoral",
    "lightcyan",
    "lightgoldenrodyellow",
    "lightgray",
    "lightgreen",
    "lightgrey",
    "lightpink",
    "lightsalmon",
    "lightseagreen",
    "lightskyblue",
    "lightslategray",
    "lightslategrey",
    "lightsteelblue",
    "lightyellow",
    "lime",
    "limegreen",
    "linen",
    "magenta",
    "maroon",
    "mediumaquamarine",
    "mediumblue",
    "mediumorchid",
    "mediumpurple",
    "mediumseagreen",
    "mediumslateblue",
    "mediumspringgreen",
    "mediumturquoise",
    "mediumvioletred",
    "midnightblue",
    "mintcream",
    "mistyrose",
    "moccasin",
    "navajowhite",
    "navy",
    "oldlace",
    "olive",
    "olivedrab",
    "orange",
    "orangered",
    "orchid",
    "palegoldenrod",
    "palegreen",
    "paleturquoise",
    "palevioletred",
    "papayawhip",
    "peachpuff",
    "peru",
    "pink",
    "plum",
    "powderblue",
    "purple",
    "rebeccapurple",
    "red",
    "rosybrown",
    "royalblue",
    "saddlebrown",
    "salmon",
    "sandybrown",
    "seagreen",
    "seashell",
    "sienna",
    "silver",
    "skyblue",
    "slateblue",
    "slategray",
    "slategrey",
    "snow",
    "springgreen",
    "steelblue",
    "tan",
    "teal",
    "thistle",
    "tomato",
    "turquoise",
    "violet",
    "wheat",
    "white",
    "whitesmoke",
    "yellow",
    "yellowgreen",
];

/// Mirrors `parseThemeColorUnclipped` on the JS side: the CSS color syntaxes the shipped
/// parser can resolve. Anything this rejects would be silently dropped by
/// `refreshEnvironmentThemes`, so rejecting here keeps `theme set` honest.
fn is_parseable_css_color(raw: &str) -> bool {
    let value = raw.trim().to_ascii_lowercase();
    if value == "transparent" {
        return true;
    }
    if NAMED_CSS_COLORS.contains(&value.as_str()) {
        return true;
    }
    let hex = value.strip_prefix('#');
    if let Some(hex) = hex {
        return matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    let Some((kind, body)) = value
        .split_once('(')
        .and_then(|(k, rest)| rest.strip_suffix(')').map(|b| (k, b)))
    else {
        return false;
    };
    if !matches!(
        kind,
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" | "lab" | "lch" | "oklab" | "oklch" | "color"
    ) {
        return false;
    }
    if body.trim().is_empty() {
        return false;
    }
    // No nested functions and no unbalanced parentheses.
    if body.contains('(') || body.contains(')') {
        return false;
    }
    true
}
fn validate_color_roles(value: &Value) -> Result<(), String> {
    let colors = value.as_object().ok_or("Theme colors must be an object.")?;
    for (role, color) in colors {
        if !THEME_COLOR_ROLES.contains(&role.as_str()) {
            return Err(format!("Unknown theme color role `{role}`."));
        }
        let Some(text) = color.as_str() else {
            return Err(format!("Theme color `{role}` must be non-empty text."));
        };
        if text.trim().is_empty() {
            return Err(format!("Theme color `{role}` must be non-empty text."));
        }
        // The JS consumer resolves every role through `toCanonicalThemeColor` and drops the
        // whole document when any value fails to parse. Accepting an unparseable value here
        // would report `theme set` success for a theme the app then silently discards.
        if !is_parseable_css_color(text) {
            return Err(format!(
                "Theme color `{role}` is not a color the app can parse: `{text}`."
            ));
        }
    }
    Ok(())
}

fn atomic_write(path: &Path, content: &[u8]) -> Result<(), String> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let token = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    atomic_write_with_token(path, content, token)
}

fn atomic_write_with_token(path: &Path, content: &[u8], token: u64) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create directory {}: {e}", parent.display()))?;
    }
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("theme"),
        std::process::id(),
        token
    );
    let tmp_path = path.with_file_name(tmp_name);
    {
        let mut file = fs::File::create_new(&tmp_path)
            .map_err(|e| format!("Failed to create temp file {}: {e}", tmp_path.display()))?;
        file.write_all(content)
            .map_err(|e| format!("Failed to write temp file {}: {e}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|e| format!("Failed to flush temp file {}: {e}", tmp_path.display()))?;
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to rename {} to {}: {e}",
            tmp_path.display(),
            path.display()
        ));
    }
    if let Some(parent) = path.parent() {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

pub fn read_theme_settings_in(settings_path: &Path) -> EnvironmentThemeSettings {
    let Ok(bytes) = fs::read(settings_path) else {
        return EnvironmentThemeSettings::default();
    };
    let mut settings: EnvironmentThemeSettings = serde_json::from_slice(&bytes).unwrap_or_default();
    if settings.default_theme_id.as_deref() == Some("charcoal") {
        settings.default_theme_id = Some("dark".to_string());
    }
    settings
}

pub fn write_theme_settings_in(
    settings_path: &Path,
    settings: &EnvironmentThemeSettings,
) -> Result<(), String> {
    let payload = serde_json::to_vec_pretty(settings)
        .map_err(|e| format!("Failed to serialize theme settings: {e}"))?;
    atomic_write(settings_path, &payload)
}

/// Extension and MIME type of each background format, in lookup order.
const BACKGROUND_FORMATS: [(&str, &str); 4] = [
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("png", "image/png"),
    ("webp", "image/webp"),
];

pub fn find_theme_background_in(themes_dir: &Path, theme_id: &str) -> Option<ThemeBackgroundAsset> {
    if !is_valid_theme_id(theme_id) {
        return None;
    }
    for (ext, mime) in BACKGROUND_FORMATS {
        let candidate = themes_dir.join(format!("{theme_id}.{ext}"));
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_BACKGROUND_IMAGE_BYTES {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        return Some(ThemeBackgroundAsset {
            path: candidate,
            mime_type: mime,
            revision: format!("{ext}:{}:{mtime}", meta.len()),
        });
    }
    None
}

pub fn read_theme_background_bytes_in(
    themes_dir: &Path,
    theme_id: &str,
) -> Result<(Vec<u8>, &'static str, String), String> {
    let asset = find_theme_background_in(themes_dir, theme_id)
        .ok_or_else(|| format!("No background image published for theme `{theme_id}`."))?;
    let bytes = fs::read(&asset.path).map_err(|e| {
        format!(
            "Failed to read background image {}: {e}",
            asset.path.display()
        )
    })?;
    if bytes.len() as u64 > MAX_BACKGROUND_IMAGE_BYTES {
        return Err("Background image exceeds 16 MiB limit.".to_string());
    }
    Ok((bytes, asset.mime_type, asset.revision))
}

pub fn read_published_themes_in(
    themes_dir: &Path,
    settings_path: &Path,
) -> EnvironmentThemesSnapshot {
    let settings = read_theme_settings_in(settings_path);
    let mut themes = Vec::new();
    if let Ok(entries) = fs::read_dir(themes_dir) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        files.sort();
        for path in files {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_valid_theme_id(stem) || is_reserved_publish_id(stem) {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_THEME_FILE_BYTES {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(mut doc) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let Ok((name, appearance, has_css)) = validate_theme_json_value(&doc, true) else {
                continue;
            };
            if let Some(obj) = doc.as_object_mut() {
                obj.insert("id".to_string(), Value::String(stem.to_string()));
            }
            let bg = find_theme_background_in(themes_dir, stem);
            themes.push(PublishedThemeEntry {
                id: stem.to_string(),
                name,
                appearance,
                has_css,
                has_background: bg.is_some(),
                background_revision: bg.map(|b| b.revision),
                document: doc,
            });
        }
    }
    EnvironmentThemesSnapshot {
        themes_dir: themes_dir.to_string_lossy().into_owned(),
        default_theme_id: settings.default_theme_id,
        default_appearance: settings.default_appearance,
        revision: settings.revision,
        themes,
    }
}

/// Whether both paths name one existing file, also through a relative or symlinked spelling.
/// Paths that cannot be resolved are different files unless they are spelled the same.
fn is_same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// Removes the theme's backgrounds in every format but `kept_ext`; lookup returns the first
/// format it finds, so an earlier publish's image would otherwise keep being served.
fn remove_other_backgrounds_in(
    themes_dir: &Path,
    theme_id: &str,
    kept_ext: &str,
) -> Result<(), String> {
    for (ext, _) in BACKGROUND_FORMATS {
        if ext == kept_ext {
            continue;
        }
        let stale = themes_dir.join(format!("{theme_id}.{ext}"));
        match fs::remove_file(&stale) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "Failed to remove old background image {}: {e}",
                    stale.display()
                ));
            }
        }
    }
    Ok(())
}

pub fn set_environment_theme_in(
    themes_dir: &Path,
    settings_path: &Path,
    target: Option<&str>,
    appearance: Option<&str>,
) -> Result<EnvironmentThemesSnapshot, String> {
    if let Some(app) = appearance {
        if !is_valid_appearance(app) {
            return Err(format!(
                "Invalid appearance `{app}`. Expected \"light\", \"dark\", or \"system\"."
            ));
        }
    }
    if target.is_none() && appearance.is_none() {
        return Err("Provide a theme id/file path, `--appearance`, or both.".to_string());
    }

    let mut settings = read_theme_settings_in(settings_path);
    if let Some(target_str) = target {
        let target_path = Path::new(target_str);
        if target_path.is_file() {
            let file = fs::File::open(target_path)
                .map_err(|e| format!("Failed to read {}: {e}", target_path.display()))?;
            let meta = file
                .metadata()
                .map_err(|e| format!("Failed to stat {}: {e}", target_path.display()))?;
            if meta.len() > MAX_THEME_FILE_BYTES {
                return Err(format!(
                    "Theme file exceeds maximum size ({MAX_THEME_FILE_BYTES} bytes)."
                ));
            }
            let mut raw_bytes = Vec::new();
            file.take(MAX_THEME_FILE_BYTES + 1)
                .read_to_end(&mut raw_bytes)
                .map_err(|e| format!("Failed to read {}: {e}", target_path.display()))?;
            if raw_bytes.len() as u64 > MAX_THEME_FILE_BYTES {
                return Err(format!(
                    "Theme file exceeds maximum size ({MAX_THEME_FILE_BYTES} bytes)."
                ));
            }
            let raw = String::from_utf8(raw_bytes)
                .map_err(|e| format!("Theme file is not valid UTF-8: {e}"))?;
            let mut value: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("Invalid theme JSON in {}: {e}", target_path.display()))?;
            let (name, _app, _css) = validate_theme_json_value(&value, false)?;
            let stem_id = derive_theme_id_from_str(&name);
            let theme_id = match value.get("id") {
                Some(id) => id
                    .as_str()
                    .filter(|id| is_valid_theme_id(id))
                    .ok_or("Invalid theme id; expected 1-48 lowercase letters, digits or hyphens.")?
                    .to_string(),
                None => stem_id,
            };
            if !is_valid_theme_id(&theme_id) {
                return Err(format!("Invalid theme id `{theme_id}`."));
            }
            if is_reserved_publish_id(&theme_id) {
                return Err(format!(
                    "Theme id `{theme_id}` is reserved and cannot be published."
                ));
            }
            if let Some(obj) = value.as_object_mut() {
                obj.insert("id".to_string(), Value::String(theme_id.clone()));
            }
            let normalized = serde_json::to_vec_pretty(&value)
                .map_err(|e| format!("Failed to serialize normalized theme: {e}"))?;
            let dest = themes_dir.join(format!("{theme_id}.json"));
            atomic_write(&dest, &normalized)?;
            if let (Some(src_dir), Some(src_stem)) = (
                target_path.parent(),
                target_path.file_stem().and_then(|s| s.to_str()),
            ) {
                if let Some(bg) = find_theme_background_in(src_dir, src_stem) {
                    if let Some(ext) = bg.path.extension().and_then(|e| e.to_str()) {
                        let bg_dest = themes_dir.join(format!("{theme_id}.{ext}"));
                        if !is_same_file(&bg_dest, &bg.path) {
                            let bg_bytes = fs::read(&bg.path).map_err(|e| {
                                format!(
                                    "Failed to read background image {}: {e}",
                                    bg.path.display()
                                )
                            })?;
                            atomic_write(&bg_dest, &bg_bytes)?;
                            remove_other_backgrounds_in(themes_dir, &theme_id, ext)?;
                        }
                    }
                }
            }
            settings.default_theme_id = Some(theme_id);
        } else {
            if !is_valid_theme_id(target_str) {
                return Err(format!(
                    "Unknown theme file and invalid theme id `{target_str}`."
                ));
            }
            let published_file = themes_dir.join(format!("{target_str}.json"));
            if !is_built_in_theme_id(target_str) && !published_file.is_file() {
                return Err(format!(
                    "Theme `{target_str}` is neither a built-in theme nor published in {}.",
                    themes_dir.display()
                ));
            }
            settings.default_theme_id = Some(target_str.to_string());
        }
    }

    if let Some(app) = appearance {
        settings.default_appearance = Some(app.to_string());
    }
    settings.revision = settings.revision.saturating_add(1);
    write_theme_settings_in(settings_path, &settings)?;
    Ok(read_published_themes_in(themes_dir, settings_path))
}

pub fn clear_environment_theme_in(
    themes_dir: &Path,
    settings_path: &Path,
) -> Result<EnvironmentThemesSnapshot, String> {
    let mut settings = read_theme_settings_in(settings_path);
    settings.default_theme_id = None;
    settings.default_appearance = None;
    settings.revision = settings.revision.saturating_add(1);
    write_theme_settings_in(settings_path, &settings)?;
    Ok(read_published_themes_in(themes_dir, settings_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn publishes_t3_shorthand_atomically_and_resolves_sidecar_background() {
        let dir = tempdir().expect("tempdir");
        let themes_dir = dir.path().join("themes");
        let settings_path = dir.path().join("theme-settings.json");
        let src_file = dir.path().join("nightfall.json");
        fs::write(
            &src_file,
            r##"{"name":"Nightfall","appearance":"dark","canvas":"#1a1b26","accent":"#7aa2f7"}"##,
        )
        .expect("write src");

        let snap = set_environment_theme_in(
            &themes_dir,
            &settings_path,
            Some(src_file.to_str().unwrap()),
            Some("dark"),
        )
        .expect("publish");
        assert_eq!(snap.default_theme_id.as_deref(), Some("nightfall"));
        assert_eq!(snap.default_appearance.as_deref(), Some("dark"));
        assert_eq!(snap.revision, 1);
        assert_eq!(snap.themes.len(), 1);
        assert_eq!(snap.themes[0].id, "nightfall");
        assert!(!snap.themes[0].has_background);

        fs::write(themes_dir.join("nightfall.png"), b"\x89PNG\r\n\x1a\nfake").expect("write png");
        let snap2 = read_published_themes_in(&themes_dir, &settings_path);
        assert!(snap2.themes[0].has_background);
        let (bytes, mime, _rev) =
            read_theme_background_bytes_in(&themes_dir, "nightfall").expect("bg bytes");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\nfake");

        let cleared = clear_environment_theme_in(&themes_dir, &settings_path).expect("clear");
        assert_eq!(cleared.default_theme_id, None);
        assert_eq!(cleared.default_appearance, None);
        assert_eq!(cleared.themes.len(), 1);
    }

    #[test]
    fn rejects_reserved_publish_ids_and_unknown_ids() {
        let dir = tempdir().expect("tempdir");
        let themes_dir = dir.path().join("themes");
        let settings_path = dir.path().join("theme-settings.json");
        let reserved_file = dir.path().join("dark.json");
        fs::write(
            &reserved_file,
            r##"{"id":"dark","name":"Dark","appearance":"dark","canvas":"#000","accent":"#fff"}"##,
        )
        .expect("write");
        let err = set_environment_theme_in(
            &themes_dir,
            &settings_path,
            Some(reserved_file.to_str().unwrap()),
            None,
        )
        .expect_err("reserved should fail");
        assert!(err.contains("reserved"));

        let missing = set_environment_theme_in(&themes_dir, &settings_path, Some("nope-id"), None)
            .expect_err("unknown id should fail");
        assert!(missing.contains("neither a built-in"));

        let ok = set_environment_theme_in(&themes_dir, &settings_path, Some("t3-chat"), None)
            .expect("built-in curated id allowed");
        assert_eq!(ok.default_theme_id.as_deref(), Some("t3-chat"));
    }

    fn cli_publish(root: &Path, document: &Value) -> Result<String, String> {
        use crate::cli::theme::{execute_theme_cli_in, ThemeCliCommand};
        let file = root.join("import.json");
        fs::write(&file, serde_json::to_vec(document).unwrap()).unwrap();
        execute_theme_cli_in(
            ThemeCliCommand::Set {
                target: Some(file.to_string_lossy().into_owned()),
                appearance: None,
                json: true,
            },
            &root.join("themes"),
            &root.join("settings.json"),
        )
    }

    #[test]
    fn cli_accepts_pinned_moon_haze_and_exact_reserved_ids() {
        let dir = tempdir().unwrap();
        // SunkenInTime/t3-themes b5d21e635c1b453bd57a0e0925a9525841570606.
        let mut document: Value = serde_json::from_str(MOON_HAZE).unwrap();
        let output: Value =
            serde_json::from_str(&cli_publish(dir.path(), &document).unwrap()).unwrap();
        assert_eq!(output["defaultThemeId"], "moon-haze");
        let snapshot = read_published_themes_in(
            &dir.path().join("themes"),
            &dir.path().join("settings.json"),
        );
        assert_eq!(snapshot.themes[0].document, document);
        for id in ["t3-soft", "t3-soft-blue", "x", &"a".repeat(48)] {
            document["id"] = Value::from(id);
            cli_publish(dir.path(), &document).unwrap();
        }
        for id in RESERVED_PUBLISH_IDS {
            document["id"] = Value::from(*id);
            assert!(cli_publish(dir.path(), &document).is_err(), "reserved {id}");
        }
        for id in ["", "-x", "UPPER", "bad_id", &"a".repeat(49)] {
            document["id"] = Value::from(id);
            assert!(cli_publish(dir.path(), &document).is_err(), "invalid {id}");
        }
        assert_eq!(
            BUILT_IN_THEME_IDS,
            ["system", "light", "dark", "t3-chat", "grove", "ocean", "ember", "iris"]
        );
        for name in ["", "X", "!", "a b", &"long-name-".repeat(20)] {
            assert!(is_valid_theme_id(&derive_theme_id_from_str(name)));
        }
    }

    #[test]
    fn cli_enforces_utf16_css_and_trimmed_name_boundaries() {
        let dir = tempdir().unwrap();
        let mut document = serde_json::json!({
            "version": 1, "id": "unicode", "name": " Unicode ",
            "appearance": "dark", "colors": {"canvas": "#123456"},
            "css": "\u{1f600}".repeat(50_000)
        });
        assert_eq!(document["css"].as_str().unwrap().len(), 200_000);
        cli_publish(dir.path(), &document).unwrap();
        document["css"] = Value::from(format!("{}a", "\u{1f600}".repeat(50_000)));
        assert!(cli_publish(dir.path(), &document).is_err());
        document["css"] = Value::from("");
        document["name"] = Value::from(format!(" {} ", "\u{1f600}".repeat(24)));
        cli_publish(dir.path(), &document).unwrap();
        document["name"] = Value::from(format!("{}a", "\u{1f600}".repeat(24)));
        assert!(cli_publish(dir.path(), &document).is_err());
        document["name"] = Value::from("   ");
        assert!(cli_publish(dir.path(), &document).is_err());
    }

    #[test]
    fn cli_rejects_unknown_roles_and_same_appearance_variants() {
        let dir = tempdir().unwrap();
        let base = serde_json::json!({"version": 1, "id": "custom", "name": "Custom",
            "appearance": "dark", "colors": {"canvas": "#123456"}});
        for (key, value) in [
            ("colors", serde_json::json!({"unknownRole": "#fff"})),
            ("colors", serde_json::json!({"canvas": 3})),
            (
                "variants",
                serde_json::json!({"light": {"unknownRole": "#fff"}}),
            ),
            ("variants", serde_json::json!({"dark": {"canvas": "#fff"}})),
            (
                "variants",
                serde_json::json!({"system": {"canvas": "#fff"}}),
            ),
            ("css", Value::from(3)),
            ("version", Value::from(2)),
        ] {
            let mut document = base.clone();
            document[key] = value;
            assert!(cli_publish(dir.path(), &document).is_err(), "{key}");
        }
        let shorthand = serde_json::json!({"name":"Soft", "appearance":"dark",
            "canvas":"#000", "accent":"#fff", "colors":{"unknownRole":"#fff"}});
        assert!(cli_publish(dir.path(), &shorthand).is_err());
    }

    #[test]
    fn legacy_disk_documents_and_charcoal_settings_remain_readable() {
        let dir = tempdir().unwrap();
        let themes = dir.path().join("themes");
        let settings = dir.path().join("settings.json");
        fs::create_dir_all(&themes).unwrap();
        let legacy = serde_json::json!({"version":1,"id":"legacy","name":"Legacy",
            "base":"dark","tokens":{"--background":"#123456"},
            "variants":{"light":{"--background":"#fafafa"}}});
        fs::write(
            themes.join("legacy.json"),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        fs::write(&settings, r#"{"defaultThemeId":"charcoal","revision":9}"#).unwrap();
        let snapshot = read_published_themes_in(&themes, &settings);
        assert_eq!(snapshot.default_theme_id.as_deref(), Some("dark"));
        assert_eq!(snapshot.revision, 9);
        assert_eq!(snapshot.themes.len(), 1);
        assert_eq!(snapshot.themes[0].document, legacy);
        assert!(cli_publish(dir.path(), &legacy).is_err());
    }

    #[test]
    fn cli_publishes_v1_without_id_copies_sidecar_background_and_rejects_empty_variant() {
        let dir = tempdir().unwrap();
        let themes_dir = dir.path().join("themes");
        let settings_path = dir.path().join("theme-settings.json");

        let src_json = dir.path().join("inkgrid.json");
        let src_bg = dir.path().join("inkgrid.webp");
        fs::write(
            &src_json,
            r##"{"version":1,"name":"Inkgrid","appearance":"dark","colors":{"canvas":"#111318","accent":"#5e6ad2"}}"##,
        )
        .unwrap();
        fs::write(&src_bg, b"RIFFxxxxWEBPVP8 ").unwrap();

        let snap = set_environment_theme_in(
            &themes_dir,
            &settings_path,
            Some(src_json.to_str().unwrap()),
            None,
        )
        .expect("v1 without id should derive id from name");
        assert_eq!(snap.default_theme_id.as_deref(), Some("inkgrid"));
        assert_eq!(snap.themes.len(), 1);
        assert_eq!(snap.themes[0].id, "inkgrid");
        assert!(snap.themes[0].has_background);

        let (bytes, mime, _rev) =
            read_theme_background_bytes_in(&themes_dir, "inkgrid").expect("copied sidecar");
        assert_eq!(mime, "image/webp");
        assert_eq!(bytes, b"RIFFxxxxWEBPVP8 ");

        let empty_variant = serde_json::json!({
            "version": 1,
            "id": "empty-var",
            "name": "Empty Variant",
            "appearance": "dark",
            "colors": {"canvas": "#111111"},
            "variants": {"light": {}}
        });
        assert!(cli_publish(dir.path(), &empty_variant).is_err());
    }

    #[test]
    fn republishing_with_another_background_format_replaces_the_old_image() {
        let dir = tempdir().unwrap();
        let themes_dir = dir.path().join("themes");
        let settings_path = dir.path().join("theme-settings.json");
        let src_json = dir.path().join("inkgrid.json");
        fs::write(
            &src_json,
            r##"{"version":1,"name":"Inkgrid","appearance":"dark","colors":{"canvas":"#111318","accent":"#5e6ad2"}}"##,
        )
        .unwrap();
        let publish = |path: &Path| {
            set_environment_theme_in(
                &themes_dir,
                &settings_path,
                Some(path.to_str().unwrap()),
                None,
            )
            .expect("publish")
        };

        let old_bg = dir.path().join("inkgrid.jpg");
        fs::write(&old_bg, b"old jpg").unwrap();
        publish(&src_json);

        fs::remove_file(&old_bg).unwrap();
        let new_bg = dir.path().join("inkgrid.webp");
        fs::write(&new_bg, b"new webp").unwrap();
        publish(&src_json);
        let (bytes, mime, _rev) = read_theme_background_bytes_in(&themes_dir, "inkgrid").unwrap();
        assert_eq!((bytes.as_slice(), mime), (&b"new webp"[..], "image/webp"));
        assert!(!themes_dir.join("inkgrid.jpg").exists());

        // JSON alone keeps the wallpaper.
        fs::remove_file(&new_bg).unwrap();
        assert!(publish(&src_json).themes[0].has_background);

        // Publishing a file already in the themes directory deletes nothing.
        fs::write(themes_dir.join("inkgrid.png"), b"added png").unwrap();
        for target in ["inkgrid.json", "../themes/inkgrid.json"] {
            publish(&themes_dir.join(target));
            assert!(themes_dir.join("inkgrid.png").exists(), "{target}");
            assert!(themes_dir.join("inkgrid.webp").exists(), "{target}");
        }
    }

    #[test]
    fn unresolvable_paths_are_not_the_same_file() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing.png");
        assert!(!is_same_file(&missing, &dir.path().join("other.png")));
        assert!(is_same_file(&missing, &missing));
    }

    const MOON_HAZE: &str = r####"{
  "version": 1,
  "id": "moon-haze",
  "name": "Moon Haze",
  "appearance": "dark",
  "author": "mzhakuda",
  "description": "Dusk slate to moonlit linen: a vertical haze with fine film grain.",
  "colors": {
    "canvas": "#232836",
    "chrome": "#1e222d",
    "toolbar": "#1e222d",
    "toolbarForeground": "#E2D8C7",
    "toolbarBorder": "#2E3341",
    "toolbarControl": "#2A2F3C",
    "toolbarControlForeground": "#E2D8C7",
    "toolbarControlHover": "#343947",
    "surface": "#2A2F3C",
    "surfaceRaised": "#323745",
    "surfaceOverlay": "#2C3140",
    "text": "#ECE6DA",
    "textMuted": "#CFCAC1",
    "border": "#3A404E",
    "input": "#3A404E",
    "focus": "#A19D98",
    "accent": "#E2D8C7",
    "accentForeground": "#232836",
    "accentSurface": "#3B3D44",
    "accentSurfaceForeground": "#E8DFCF",
    "secondary": "#2E3341",
    "secondaryForeground": "#E2D8C7",
    "muted": "#2A2F3C",
    "mutedForeground": "#CFCAC1",
    "placeholder": "#A5A7AF",
    "secondaryLabel": "#CFCAC1",
    "iconMuted": "#A19D98",
    "error": "#F4A9A0",
    "errorForeground": "#F7BDB5",
    "errorSurface": "#3A2629",
    "warning": "#E2BE82",
    "warningForeground": "#EBCB96",
    "warningSurface": "#3A3226",
    "update": "#B4C0D6",
    "updateForeground": "#C6CEDC",
    "updateSurface": "#2B3242",
    "messageSurface": "#3A404E",
    "messageForeground": "#EFE9DE",
    "messageAction": "#E2D8C7",
    "messageActionForeground": "#232836",
    "messageActionHover": "#EEE6D8",
    "codeBackground": "#1C202A",
    "codeForeground": "#DCD5C9",
    "searchMatchBackground": "#4A4B4F",
    "searchMatchForeground": "#F3EEE4",
    "searchMatchActiveBackground": "#7A746A",
    "searchMatchActiveForeground": "#FFFFFF",
    "sidebar": "#1E222D",
    "sidebarForeground": "#E2D8C7",
    "sidebarMutedForeground": "#B5B1AA",
    "sidebarControlSurface": "#2A2F3C",
    "sidebarRowHover": "#282D39",
    "sidebarRowActive": "#303542",
    "sidebarRowSelected": "#383D4A",
    "sidebarBorder": "#2C303C",
    "terminalBackground": "#1C202A",
    "terminalForeground": "#E2D8C7",
    "terminalCursor": "#E2D8C7",
    "terminalSelection": "#3A404E",
    "terminalScrollbar": "#666D7D",
    "terminalScrollbarHover": "#7A8191"
  },
  "variants": {
    "light": {
      "canvas": "#EFEAE1",
      "chrome": "#E6DFD2",
      "toolbar": "#E6DFD2",
      "toolbarForeground": "#232836",
      "toolbarBorder": "#D3CBBD",
      "toolbarControl": "#F4F0E8",
      "toolbarControlForeground": "#232836",
      "toolbarControlHover": "#EBE5DA",
      "surface": "#F4F0E8",
      "surfaceRaised": "#F8F5EF",
      "surfaceOverlay": "#F6F2EB",
      "text": "#232836",
      "textMuted": "#42464F",
      "border": "#D3CBBD",
      "input": "#CFC7B9",
      "focus": "#626670",
      "accent": "#3A404E",
      "accentForeground": "#F4F0E8",
      "accentSurface": "#E2D8C7",
      "accentSurfaceForeground": "#2C303C",
      "secondary": "#E9E3D8",
      "secondaryForeground": "#232836",
      "muted": "#ECE6DC",
      "mutedForeground": "#42464F",
      "placeholder": "#626670",
      "secondaryLabel": "#42464F",
      "iconMuted": "#5E626C",
      "error": "#8C2727",
      "errorForeground": "#7A2020",
      "errorSurface": "#F3DCD6",
      "warning": "#6D4206",
      "warningForeground": "#5E3905",
      "warningSurface": "#F2E5CC",
      "update": "#3B4964",
      "updateForeground": "#323E56",
      "updateSurface": "#E2E3E6",
      "messageSurface": "#E2D8C7",
      "messageForeground": "#232836",
      "messageAction": "#3A404E",
      "messageActionForeground": "#F4F0E8",
      "messageActionHover": "#2C313D",
      "codeBackground": "#E9E3D8",
      "codeForeground": "#2A2F3C",
      "searchMatchBackground": "#E2D8C7",
      "searchMatchForeground": "#232836",
      "searchMatchActiveBackground": "#C9BDA6",
      "searchMatchActiveForeground": "#1A1D27",
      "sidebar": "#E6DFD2",
      "sidebarForeground": "#232836",
      "sidebarMutedForeground": "#494D57",
      "sidebarControlSurface": "#EEE8DE",
      "sidebarRowHover": "#DDD5C7",
      "sidebarRowActive": "#D5CCBC",
      "sidebarRowSelected": "#CEC4B2",
      "sidebarBorder": "#D3CBBD",
      "terminalBackground": "#E9E3D8",
      "terminalForeground": "#232836",
      "terminalCursor": "#3A404E",
      "terminalSelection": "#D5CCBC",
      "terminalScrollbar": "#787268",
      "terminalScrollbarHover": "#69635A"
    }
  },
  "css": ".dark{--mh-haze:linear-gradient(180deg,#2A3040 0%,#3D3F47 25%,#4A4641 50%,#323847 75%,#232836 100%);--mh-top:#2A3040;--mh-grain:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.19'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-grain-h:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.2'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-grain-s:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.236'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-side:#1e222d;--mh-glass:rgba(49,55,70,.84)}\n:root:not(.dark){--mh-haze:linear-gradient(180deg,#C6CCD6 0%,#DFDBD3 25%,#EFE8DB 50%,#D1D5DD 75%,#BCC2CE 100%);--mh-top:#C6CCD6;--mh-grain:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.417'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-grain-h:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.313'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-grain-s:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.477'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-side:#e6dfd2;--mh-glass:rgba(248,245,239,.8)}\n[data-workspace-area=\"conversation\"]{background:var(--mh-grain),var(--mh-haze)!important;background-blend-mode:soft-light,normal!important}\n[data-workspace-area=\"conversation\"] .messages-timeline-scroll{background:transparent!important}\n[data-chat-header]{background:var(--mh-grain-h),var(--mh-top)!important;background-blend-mode:soft-light,normal!important}\n[data-slot=\"sidebar-inner\"]{background:var(--mh-grain-s),var(--mh-side)!important;background-blend-mode:soft-light,normal!important}\n[data-slot=\"composer-host\"]{background:var(--mh-glass)!important;backdrop-filter:blur(8px) saturate(1.04)}\n.dark [data-slot=\"composer-host\"]{--chat-composer-outline:rgba(226,216,199,.17)!important;--chat-composer-highlight:rgba(226,216,199,.10)!important;outline:1px solid rgba(226,216,199,.16)!important;outline-offset:-1px!important;box-shadow:0 8px 24px rgba(10,12,18,.32)!important}\n@media (prefers-reduced-transparency:reduce){[data-slot=\"composer-host\"]{backdrop-filter:none!important}.dark [data-slot=\"composer-host\"]{background:#313746!important}:root:not(.dark) [data-slot=\"composer-host\"]{background:#F4F0E8!important}}\n.dark .chat-markdown-codeblock :is(span[style*=\"#636363\" i],span[style*=\"99, 99, 99\"],span[style*=\"99,99,99\"]){color:#9A968F!important}\n.dark [data-user-message-bubble]{box-shadow:inset 0 0 0 1px rgba(226,216,199,.14)!important}\n:root:not(.dark) [data-user-message-bubble]{box-shadow:inset 0 0 0 1px rgba(58,64,78,.14)!important}"
}"####;
}
