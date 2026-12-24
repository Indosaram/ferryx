//! Cross-platform OS system accent color detection.
//!
//! Reads the operating system's configured accent color as a normalized lowercase
//! `#rrggbb` hex string, plus a short identifier describing the detection source:
//! - macOS: `NSColor::controlAccentColor()` converted to sRGB (`"macos-control-accent"`)
//! - Windows: `DwmGetColorizationColor` with HKCU DWM `AccentColor` fallback (`"windows-dwm"`)
//! - Linux: XDG desktop portal `accent-color` (`"xdg-portal"`), KDE `kdeglobals`
//!   (`"kdeglobals"`), or `matugen` palette JSON (`"matugen"`)
//!
//! All synchronous OS, filesystem, and subprocess operations are executed by callers
//! via `ferryx_foundation::blocking::run_blocking`.

use serde::{Deserialize, Serialize};

/// Detected OS system accent color and the backend source that supplied it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformAccent {
    pub hex: Option<String>,
    pub source: String,
}

impl PlatformAccent {
    /// Returns an empty result when no OS accent color is available.
    pub fn none() -> Self {
        Self {
            hex: None,
            source: "none".to_string(),
        }
    }
}

/// Formats 8-bit RGB channels as lowercase `#rrggbb`.
pub fn rgb_to_hex(r: u8, g: u8, b: u8) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Normalizes a 6-digit hex color (with or without leading `#`) to lowercase `#rrggbb`.
pub fn normalize_hex_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("#{}", hex.to_ascii_lowercase()))
}

fn unit_float_to_u8(value: f64) -> Option<u8> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return None;
    }
    Some((value * 255.0).round().clamp(0.0, 255.0) as u8)
}

/// Parses XDG desktop portal `accent-color` tuple output from `gdbus call`.
///
/// Accepts variants such as:
/// - `(<(0.20784313725490197, 0.5176470588235295, 0.8941176470588236)>,)`
/// - `(<<(0.2, 0.5, 0.9)>>)`
/// - `(0.2, 0.5, 0.9)`
///
/// Rejects out-of-range (`< 0.0` or `> 1.0`), non-finite (`NaN`/`inf`), or wrong-arity tuples.
pub fn parse_portal_accent_tuple(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Locate the innermost balanced `(...)` that contains the 3-tuple of floats.
    let mut best_inner: Option<&str> = None;
    let close_idx = trimmed.find(')')?;
    let before_close = &trimmed[..close_idx];
    let open_idx = before_close.rfind('(')?;
    let inner = before_close[open_idx + 1..].trim();
    if !inner.is_empty() {
        best_inner = Some(inner);
    }

    let inner = best_inner?;
    let parts: Vec<&str> = inner.split(',').collect();
    if parts.len() != 3 {
        return None;
    }

    let mut channels = [0u8; 3];
    for (idx, part) in parts.iter().enumerate() {
        let token = part.trim().strip_prefix("double ").unwrap_or(part.trim());
        let parsed: f64 = token.parse().ok()?;
        channels[idx] = unit_float_to_u8(parsed)?;
    }

    Some(rgb_to_hex(channels[0], channels[1], channels[2]))
}

/// Parses KDE `~/.config/kdeglobals` `[General]` `AccentColor=r,g,b`.
///
/// Strictly requires the key inside `[General]` and three `u8` decimal channels (`0..=255`).
pub fn parse_kdeglobals_accent(contents: &str) -> Option<String> {
    let mut in_general = false;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let section = rest.strip_suffix(']')?.trim();
            in_general = section == "General";
            continue;
        }
        if !in_general {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "AccentColor" {
            continue;
        }
        let parts: Vec<&str> = value.split(',').collect();
        if parts.len() != 3 {
            return None;
        }
        let r: u8 = parts[0].trim().parse().ok()?;
        let g: u8 = parts[1].trim().parse().ok()?;
        let b: u8 = parts[2].trim().parse().ok()?;
        return Some(rgb_to_hex(r, g, b));
    }

    None
}

/// Parses `matugen` palette JSON (`material.json` or `colors.json`) for its primary hex color.
pub fn parse_matugen_accent(contents: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(contents).ok()?;
    let candidates = [
        value.pointer("/colors/primary/default/color"),
        value.pointer("/colors/primary/dark/color"),
        value.pointer("/colors/primary/light/color"),
        value.pointer("/colors/primary/color"),
        value.pointer("/colors/primary"),
        value.pointer("/primary/color"),
        value.pointer("/primary"),
    ];

    for candidate in candidates.into_iter().flatten() {
        if let Some(s) = candidate.as_str() {
            if let Some(hex) = normalize_hex_color(s) {
                return Some(hex);
            }
        }
    }

    None
}

/// Detects the current operating system's accent color synchronously.
///
/// Must be called off async executor threads (e.g. inside `ferryx_foundation::blocking::run_blocking`).
pub fn detect_platform_accent() -> PlatformAccent {
    #[cfg(target_os = "macos")]
    {
        detect_macos_accent()
    }
    #[cfg(target_os = "windows")]
    {
        detect_windows_accent()
    }
    #[cfg(target_os = "linux")]
    {
        detect_linux_accent()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        PlatformAccent::none()
    }
}

#[cfg(target_os = "macos")]
fn detect_macos_accent() -> PlatformAccent {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_app_kit::NSColor;

    let accent = NSColor::controlAccentColor();
    // SAFETY: AppKit defines `+[NSColorSpace sRGBColorSpace]` and
    // `-[NSColor colorUsingColorSpace:]` as standard macOS APIs. Dynamic
    // dispatch avoids adding the `NSColorSpace` Cargo feature to `objc2-app-kit`.
    let srgb_space: Option<Retained<AnyObject>> =
        unsafe { msg_send![class!(NSColorSpace), sRGBColorSpace] };
    let Some(srgb_space) = srgb_space else {
        return PlatformAccent::none();
    };
    let srgb: Option<Retained<NSColor>> =
        unsafe { msg_send![&accent, colorUsingColorSpace: &*srgb_space] };
    let Some(srgb) = srgb else {
        return PlatformAccent::none();
    };

    let (Some(r), Some(g), Some(b)) = (
        unit_float_to_u8(srgb.redComponent()),
        unit_float_to_u8(srgb.greenComponent()),
        unit_float_to_u8(srgb.blueComponent()),
    ) else {
        return PlatformAccent::none();
    };

    PlatformAccent {
        hex: Some(rgb_to_hex(r, g, b)),
        source: "macos-control-accent".to_string(),
    }
}

#[cfg(target_os = "windows")]
fn detect_windows_accent() -> PlatformAccent {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmGetColorizationColor(pcr_colorization: *mut u32, pf_opaque_blend: *mut i32) -> i32;
    }

    let mut color: u32 = 0;
    let mut opaque: i32 = 0;
    // SAFETY: Valid stack pointers matching DwmGetColorizationColor's C signature.
    let hr = unsafe { DwmGetColorizationColor(&mut color, &mut opaque) };
    if hr == 0 {
        let r = ((color >> 16) & 0xff) as u8;
        let g = ((color >> 8) & 0xff) as u8;
        let b = (color & 0xff) as u8;
        return PlatformAccent {
            hex: Some(rgb_to_hex(r, g, b)),
            source: "windows-dwm".to_string(),
        };
    }

    if let Some(hex) = read_windows_dwm_registry_accent() {
        return PlatformAccent {
            hex: Some(hex),
            source: "windows-dwm".to_string(),
        };
    }

    PlatformAccent::none()
}

#[cfg(target_os = "windows")]
fn read_windows_dwm_registry_accent() -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    let subkey: Vec<u16> = OsStr::new("Software\\Microsoft\\Windows\\DWM")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let value_name: Vec<u16> = OsStr::new("AccentColor")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut abgr: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;

    // SAFETY: Null-terminated UTF-16 subkey/value names and stack buffer with exact byte size.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value_name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut abgr as *mut u32).cast(),
            &mut size,
        )
    };
    if status != 0 || size != std::mem::size_of::<u32>() as u32 {
        return None;
    }

    // Windows DWM AccentColor registry DWORD is stored as 0xAABBGGRR.
    let r = (abgr & 0xff) as u8;
    let g = ((abgr >> 8) & 0xff) as u8;
    let b = ((abgr >> 16) & 0xff) as u8;
    Some(rgb_to_hex(r, g, b))
}

#[cfg(target_os = "linux")]
fn detect_linux_accent() -> PlatformAccent {
    if let Some(hex) = detect_linux_portal_accent() {
        return PlatformAccent {
            hex: Some(hex),
            source: "xdg-portal".to_string(),
        };
    }

    if let Some(hex) = detect_linux_kdeglobals_accent() {
        return PlatformAccent {
            hex: Some(hex),
            source: "kdeglobals".to_string(),
        };
    }

    if let Some(hex) = detect_linux_matugen_accent() {
        return PlatformAccent {
            hex: Some(hex),
            source: "matugen".to_string(),
        };
    }

    PlatformAccent::none()
}

#[cfg(target_os = "linux")]
fn detect_linux_portal_accent() -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.Read",
            "org.freedesktop.appearance",
            "accent-color",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut stdout = String::new();
                child.stdout.take()?.read_to_string(&mut stdout).ok()?;
                return parse_portal_accent_tuple(&stdout);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn detect_linux_kdeglobals_accent() -> Option<String> {
    let config_dir = dirs::config_dir()?;
    let contents = std::fs::read_to_string(config_dir.join("kdeglobals")).ok()?;
    parse_kdeglobals_accent(&contents)
}

#[cfg(target_os = "linux")]
fn detect_linux_matugen_accent() -> Option<String> {
    let mut candidates = Vec::new();
    if let Some(config_dir) = dirs::config_dir() {
        candidates.push(config_dir.join("matugen").join("material.json"));
    }
    if let Some(cache_dir) = dirs::cache_dir() {
        candidates.push(cache_dir.join("matugen").join("colors.json"));
    }
    for path in candidates {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if let Some(hex) = parse_matugen_accent(&contents) {
                return Some(hex);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_to_hex_formats_lowercase_padded_hex() {
        assert_eq!(rgb_to_hex(0, 0, 0), "#000000");
        assert_eq!(rgb_to_hex(255, 255, 255), "#ffffff");
        assert_eq!(rgb_to_hex(0, 122, 255), "#007aff");
        assert_eq!(rgb_to_hex(10, 11, 12), "#0a0b0c");
    }

    #[test]
    fn normalize_hex_color_validates_and_normalizes() {
        assert_eq!(normalize_hex_color("#2563EB").as_deref(), Some("#2563eb"));
        assert_eq!(
            normalize_hex_color("  007AFF \n").as_deref(),
            Some("#007aff")
        );
        assert_eq!(normalize_hex_color(""), None);
        assert_eq!(normalize_hex_color("#fff"), None);
        assert_eq!(normalize_hex_color("#12345"), None);
        assert_eq!(normalize_hex_color("#12345678"), None);
        assert_eq!(normalize_hex_color("#zzzzzz"), None);
        assert_eq!(normalize_hex_color("not-a-color"), None);
    }

    #[test]
    fn parse_portal_accent_tuple_accepts_valid_gdbus_outputs() {
        assert_eq!(
            parse_portal_accent_tuple(
                "(<(0.20784313725490197, 0.5176470588235295, 0.8941176470588236)>,)\n"
            )
            .as_deref(),
            Some("#3584e4")
        );
        assert_eq!(
            parse_portal_accent_tuple("(<<(0.0, 0.5, 1.0)>>)").as_deref(),
            Some("#0080ff")
        );
        assert_eq!(
            parse_portal_accent_tuple("(double 1.0, double 0.0, double 0.0)").as_deref(),
            Some("#ff0000")
        );
    }

    #[test]
    fn parse_portal_accent_tuple_rejects_malformed_and_out_of_range_values() {
        assert_eq!(parse_portal_accent_tuple(""), None);
        assert_eq!(parse_portal_accent_tuple("(<()>,)"), None);
        assert_eq!(parse_portal_accent_tuple("(<(0.2, 0.5)>,)"), None);
        assert_eq!(parse_portal_accent_tuple("(<(0.2, 0.5, 0.9, 1.0)>,)"), None);
        assert_eq!(parse_portal_accent_tuple("(<(-0.1, 0.5, 0.9)>,)"), None);
        assert_eq!(parse_portal_accent_tuple("(<(0.2, 1.01, 0.9)>,)"), None);
        assert_eq!(parse_portal_accent_tuple("(<(NaN, 0.5, 0.9)>,)"), None);
        assert_eq!(parse_portal_accent_tuple("(<(inf, 0.5, 0.9)>,)"), None);
        assert_eq!(parse_portal_accent_tuple("garbage without parens"), None);
    }

    #[test]
    fn parse_kdeglobals_accent_reads_general_section_only() {
        let valid = r#"
[ColorEffects:Disabled]
AccentColor=1,2,3

[General]
# KDE comment
ColorScheme=BreezeDark
AccentColor = 61, 174, 233

[Icons]
Theme=breeze
"#;
        assert_eq!(parse_kdeglobals_accent(valid).as_deref(), Some("#3daee9"));

        let wrong_section = "[Icons]\nAccentColor=61,174,233\n";
        assert_eq!(parse_kdeglobals_accent(wrong_section), None);
    }

    #[test]
    fn parse_kdeglobals_accent_rejects_corrupt_and_out_of_range_inputs() {
        assert_eq!(parse_kdeglobals_accent(""), None);
        assert_eq!(parse_kdeglobals_accent("[General\nAccentColor=1,2,3"), None);
        assert_eq!(
            parse_kdeglobals_accent("[General]\nAccentColor=256,0,0"),
            None
        );
        assert_eq!(
            parse_kdeglobals_accent("[General]\nAccentColor=-1,0,0"),
            None
        );
        assert_eq!(
            parse_kdeglobals_accent("[General]\nAccentColor=10,20"),
            None
        );
        assert_eq!(
            parse_kdeglobals_accent("[General]\nAccentColor=10,20,30,40"),
            None
        );
        assert_eq!(
            parse_kdeglobals_accent("[General]\nAccentColor=10,abc,30"),
            None
        );
        assert_eq!(
            parse_kdeglobals_accent("[General]\nAccentColor=10.5,20,30"),
            None
        );
    }

    #[test]
    fn parse_matugen_accent_handles_nested_and_flat_schemas() {
        let nested = r##"{"colors":{"primary":{"default":{"color":"#D0BCFF"}}}}"##;
        assert_eq!(parse_matugen_accent(nested).as_deref(), Some("#d0bcff"));

        let dark = r##"{"colors":{"primary":{"dark":{"color":"#7AA2F7"}}}}"##;
        assert_eq!(parse_matugen_accent(dark).as_deref(), Some("#7aa2f7"));

        let flat = r##"{"colors":{"primary":"#2563EB"}}"##;
        assert_eq!(parse_matugen_accent(flat).as_deref(), Some("#2563eb"));

        let simple = r##"{"primary":"#10b981"}"##;
        assert_eq!(parse_matugen_accent(simple).as_deref(), Some("#10b981"));

        assert_eq!(parse_matugen_accent(""), None);
        assert_eq!(parse_matugen_accent("{not json"), None);
        assert_eq!(parse_matugen_accent(r#"{"colors":{}}"#), None);
        assert_eq!(parse_matugen_accent(r#"{"primary":"not-a-hex"}"#), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn detect_platform_accent_returns_valid_macos_control_accent() {
        let accent = detect_platform_accent();
        assert_eq!(accent.source, "macos-control-accent");
        let hex = accent
            .hex
            .as_deref()
            .expect("macOS controlAccentColor must convert to #rrggbb");
        assert_eq!(hex.len(), 7, "accent hex must be #rrggbb: {hex}");
        assert!(
            hex.starts_with('#'),
            "accent hex must start with '#': {hex}"
        );
        assert!(
            hex[1..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "accent hex must be lowercase hex: {hex}"
        );
        eprintln!(
            "MACOS_HOST_ACCENT={}",
            serde_json::to_string(&accent).unwrap()
        );
    }
}
