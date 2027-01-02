use std::{
    collections::{HashMap, HashSet},
    fmt,
    io::Cursor,
    time::{Duration, Instant},
};

use base64::Engine;
use ferryx_rd_proto::{InputEvent, InputEventType, Modifiers};
use image::{
    codecs::jpeg::JpegEncoder,
    codecs::png::{CompressionType, FilterType, PngEncoder},
    ColorType, ImageEncoder,
};
use serde::{Deserialize, Serialize};

use crate::input::InputKey;

pub const MAX_SCREENSHOT_RAW_BYTES: usize = 6 * 1024 * 1024;
pub const MAX_SCREENSHOT_EDGE: u32 = 3840;
pub const DEFAULT_SCREENSHOT_MAX_EDGE: u32 = 1280;
pub const DEFAULT_JPEG_QUALITY: u8 = 82;
pub const MAX_KEY_HOLD_MS: u64 = 5_000;
pub const MAX_TYPE_DELAY_MS: u64 = 500;
pub const MAX_DRAG_DURATION_MS: u64 = 10_000;
pub const MAX_TOTAL_STEP_DELAY_MS: u64 = 15_000;
/// Most input events handed to a backend in one call, which bounds what a failed call leaves
/// unconfirmed.
pub const INPUT_BATCH_EVENTS: usize = 256;

fn default_click_count() -> u32 {
    1
}

fn default_drag_steps() -> u32 {
    10
}

fn default_drag_duration() -> u64 {
    200
}

fn default_key_hold_ms() -> u64 {
    50
}

fn default_type_delay_ms() -> u64 {
    20
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MonitorInfo {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenInfo {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    #[serde(default)]
    pub logical_width: Option<u32>,
    #[serde(default)]
    pub logical_height: Option<u32>,
    #[serde(default)]
    pub monitors: Vec<MonitorInfo>,
    pub connected_host: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CursorSnapshot {
    pub x: f32,
    pub y: f32,
    pub visible: bool,
    pub cursor_type: u8,
    pub shape_id: u32,
}

#[derive(Debug, Clone)]
pub struct CursorOverlay {
    pub cursor: CursorSnapshot,
    pub shape: Option<ferryx_rd_proto::CursorShape>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtendedScreenInfo {
    #[serde(flatten)]
    pub screen: ScreenInfo,
    #[serde(default)]
    pub active_display: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_os: Option<String>,
    #[serde(default = "default_true")]
    pub allow_input: bool,
    #[serde(default = "default_true")]
    pub allow_clipboard: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<CursorSnapshot>,
}

impl From<ScreenInfo> for ExtendedScreenInfo {
    fn from(screen: ScreenInfo) -> Self {
        Self {
            screen,
            active_display: 0,
            host_os: None,
            allow_input: true,
            allow_clipboard: true,
            cursor: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CropRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub normalized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenshotOptions {
    #[serde(default)]
    pub format: ScreenshotFormat,
    #[serde(default)]
    pub quality: Option<u8>,
    #[serde(default)]
    pub max_edge: Option<u32>,
    #[serde(default)]
    pub crop: Option<CropRect>,
    #[serde(default)]
    pub include_cursor: bool,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            format: ScreenshotFormat::Png,
            quality: None,
            max_edge: None,
            crop: None,
            include_cursor: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppliedCrop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct EncodedScreenshot {
    pub base64: String,
    pub format: ScreenshotFormat,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub bytes: usize,
    pub crop_applied: Option<AppliedCrop>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotFormat {
    #[default]
    Png,
    Jpeg,
}

#[inline]
fn bt709_to_rgb(y_val: u8, u_val: u8, v_val: u8) -> [u8; 3] {
    let y = i32::from(y_val) << 14;
    let u = i32::from(u_val) - 128;
    let v = i32::from(v_val) - 128;
    [
        ((y + 25802 * v + 8192) >> 14).clamp(0, 255) as u8,
        ((y - 3069 * u - 7669 * v + 8192) >> 14).clamp(0, 255) as u8,
        ((y + 30402 * u + 8192) >> 14).clamp(0, 255) as u8,
    ]
}

fn validate_packed_nv12(width: u32, height: u32, nv12_buf: &[u8]) -> Option<(usize, usize)> {
    let w = width as usize;
    let h = height as usize;
    // The tightly packed NV12 contract assumes even dimensions: odd width has
    // no defined chroma stride, and odd height would need rounded-up chroma
    // extents. Checked arithmetic keeps extreme dimensions from overflowing
    // the advertised-length comparison or the RGB allocation.
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        return None;
    }
    let luma = w.checked_mul(h)?;
    let expected_len = luma.checked_mul(3)? / 2;
    if nv12_buf.len() < expected_len {
        return None;
    }
    Some((w, h))
}

/// Converts a cropped (and optionally downscaled) region of tightly packed NV12
/// directly to RGB8 in a single pass using Q14 fixed-point BT.709 arithmetic.
/// Never allocates a full-frame RGB buffer when cropping or downscaling.
pub fn nv12_crop_scale_to_rgb(
    width: u32,
    height: u32,
    nv12_buf: &[u8],
    crop: Option<AppliedCrop>,
    dst_w: u32,
    dst_h: u32,
) -> Option<Vec<u8>> {
    let (w, h) = validate_packed_nv12(width, height, nv12_buf)?;
    let (src_x, src_y, src_w, src_h) = match crop {
        Some(c) => {
            let sx = (c.x as usize).min(w.saturating_sub(1));
            let sy = (c.y as usize).min(h.saturating_sub(1));
            let sw = (c.width as usize).max(1).min(w - sx);
            let sh = (c.height as usize).max(1).min(h - sy);
            (sx, sy, sw, sh)
        }
        None => (0, 0, w, h),
    };
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    if dw == 0 || dh == 0 {
        return None;
    }
    let uv_plane_start = w * h;
    let rgb_len = dw.checked_mul(dh)?.checked_mul(3)?;
    let mut rgb = vec![0u8; rgb_len];

    if dw == src_w && dh == src_h {
        let mut dy = 0usize;
        while dy < src_h {
            let sy = src_y + dy;
            let y_row = &nv12_buf[sy * w..sy * w + w];
            let uv_row =
                &nv12_buf[uv_plane_start + (sy / 2) * w..uv_plane_start + (sy / 2 + 1) * w];
            let dst_row = &mut rgb[dy * dw * 3..(dy + 1) * dw * 3];
            for dx in 0..src_w {
                let sx = src_x + dx;
                let uv_x = (sx / 2) * 2;
                let px = bt709_to_rgb(y_row[sx], uv_row[uv_x], uv_row[uv_x + 1]);
                let di = dx * 3;
                dst_row[di] = px[0];
                dst_row[di + 1] = px[1];
                dst_row[di + 2] = px[2];
            }
            dy += 1;
        }
        return Some(rgb);
    }

    // Precompute horizontal bilinear coordinates and 8-bit weights once.
    let mut x_map: Vec<(usize, usize, u32)> = Vec::with_capacity(dw);
    let max_sx = (src_x + src_w - 1) as f64;
    let scale_x = if dw > 1 {
        (src_w - 1) as f64 / (dw - 1) as f64
    } else {
        0.0
    };
    for dx in 0..dw {
        let fx = (src_x as f64 + dx as f64 * scale_x).min(max_sx);
        let x0 = fx.floor() as usize;
        let x1 = (x0 + 1).min(src_x + src_w - 1);
        let wx = ((fx - x0 as f64) * 256.0).round() as u32;
        x_map.push((x0, x1, wx.min(256)));
    }

    let max_sy = (src_y + src_h - 1) as f64;
    let scale_y = if dh > 1 {
        (src_h - 1) as f64 / (dh - 1) as f64
    } else {
        0.0
    };
    for dy in 0..dh {
        let fy = (src_y as f64 + dy as f64 * scale_y).min(max_sy);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(src_y + src_h - 1);
        let wy = (((fy - y0 as f64) * 256.0).round() as u32).min(256);
        let inv_wy = 256 - wy;

        let y_row0 = &nv12_buf[y0 * w..y0 * w + w];
        let y_row1 = &nv12_buf[y1 * w..y1 * w + w];
        let uv_y = if wy >= 128 { y1 } else { y0 } / 2;
        let uv_row = &nv12_buf[uv_plane_start + uv_y * w..uv_plane_start + (uv_y + 1) * w];
        let dst_row = &mut rgb[dy * dw * 3..(dy + 1) * dw * 3];

        for (dx, &(x0, x1, wx)) in x_map.iter().enumerate() {
            let inv_wx = 256 - wx;
            let top = u32::from(y_row0[x0]) * inv_wx + u32::from(y_row0[x1]) * wx;
            let bot = u32::from(y_row1[x0]) * inv_wx + u32::from(y_row1[x1]) * wx;
            let y_interp = ((top * inv_wy + bot * wy + 32768) >> 16) as u8;
            let uv_x = ((if wx >= 128 { x1 } else { x0 }) / 2) * 2;
            let px = bt709_to_rgb(y_interp, uv_row[uv_x], uv_row[uv_x + 1]);
            let di = dx * 3;
            dst_row[di] = px[0];
            dst_row[di + 1] = px[1];
            dst_row[di + 2] = px[2];
        }
    }

    Some(rgb)
}

pub fn nv12_to_rgb(width: u32, height: u32, nv12_buf: &[u8]) -> Option<Vec<u8>> {
    let (w, h) = validate_packed_nv12(width, height, nv12_buf)?;
    let luma = w * h;
    let expected_len = luma * 3 / 2;
    crate::frame_jpeg::nv12_planes_to_rgb(
        width,
        height,
        &nv12_buf[..luma],
        w,
        &nv12_buf[luma..expected_len],
        w,
    )
}

pub fn encode_nv12_screenshot(
    width: u32,
    height: u32,
    nv12_buf: &[u8],
    format: ScreenshotFormat,
) -> Result<String, String> {
    let rgb = nv12_to_rgb(width, height, nv12_buf)
        .ok_or_else(|| "invalid nv12 buffer size or zero dimensions".to_string())?;

    let mut output = Vec::new();
    let mut cursor = Cursor::new(&mut output);

    match format {
        ScreenshotFormat::Png => {
            let encoder =
                PngEncoder::new_with_quality(&mut cursor, CompressionType::Fast, FilterType::Sub);
            encoder
                .write_image(&rgb, width, height, ColorType::Rgb8.into())
                .map_err(|e| format!("failed to encode png: {e}"))?;
        }
        ScreenshotFormat::Jpeg => {
            let mut encoder = JpegEncoder::new_with_quality(&mut cursor, 80);
            encoder
                .encode(&rgb, width, height, ColorType::Rgb8.into())
                .map_err(|e| format!("failed to encode jpeg: {e}"))?;
        }
    }

    Ok(base64::prelude::BASE64_STANDARD.encode(&output))
}

#[allow(clippy::too_many_arguments)]
fn composite_cursor_rgba(
    img: &mut image::RgbImage,
    overlay: &CursorOverlay,
    src_width: u32,
    src_height: u32,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
) {
    if !overlay.cursor.visible || overlay.cursor.x < 0.0 || overlay.cursor.y < 0.0 {
        return;
    }
    let img_w = img.width() as i32;
    let img_h = img.height() as i32;
    if img_w <= 0 || img_h <= 0 || src_width == 0 || src_height == 0 || crop_w == 0 || crop_h == 0 {
        return;
    }
    let src_cx = overlay.cursor.x.clamp(0.0, 1.0) * (src_width - 1) as f32;
    let src_cy = overlay.cursor.y.clamp(0.0, 1.0) * (src_height - 1) as f32;
    let scale_x = img_w as f32 / crop_w as f32;
    let scale_y = img_h as f32 / crop_h as f32;
    let cx = ((src_cx - crop_x as f32) * scale_x).round() as i32;
    let cy = ((src_cy - crop_y as f32) * scale_y).round() as i32;

    if let Some(shape) = overlay.shape.as_ref() {
        let start_x = cx - (f32::from(shape.hotspot_x) * scale_x).round() as i32;
        let start_y = cy - (f32::from(shape.hotspot_y) * scale_y).round() as i32;
        let sw = i32::from(shape.width);
        let sh = i32::from(shape.height);
        if sw <= 0 || sh <= 0 {
            return;
        }
        let dst_w = ((sw as f32 * scale_x).round() as i32).max(1);
        let dst_h = ((sh as f32 * scale_y).round() as i32).max(1);
        for oy in 0..dst_h {
            let dy = start_y + oy;
            if dy < 0 || dy >= img_h {
                continue;
            }
            let sy = ((oy as i64 * sh as i64) / dst_h as i64).min((sh - 1) as i64) as usize;
            for ox in 0..dst_w {
                let dx = start_x + ox;
                if dx < 0 || dx >= img_w {
                    continue;
                }
                let sx = ((ox as i64 * sw as i64) / dst_w as i64).min((sw - 1) as i64) as usize;
                let idx = (sy * (sw as usize) + sx) * 4;
                if idx + 3 >= shape.rgba.len() {
                    continue;
                }
                let a = shape.rgba[idx + 3] as u32;
                if a == 0 {
                    continue;
                }
                let sr = shape.rgba[idx] as u32;
                let sg = shape.rgba[idx + 1] as u32;
                let sb = shape.rgba[idx + 2] as u32;
                let px = img.get_pixel_mut(dx as u32, dy as u32);
                let inv_a = 255 - a;
                px[0] = ((sr * a + px[0] as u32 * inv_a + 127) / 255) as u8;
                px[1] = ((sg * a + px[1] as u32 * inv_a + 127) / 255) as u8;
                px[2] = ((sb * a + px[2] as u32 * inv_a + 127) / 255) as u8;
            }
        }
        return;
    }

    // Fallback high-contrast cursor ring + crosshair when host sent position without RGBA shape.
    for dy in -8..=8 {
        for dx in -8..=8 {
            let px_x = cx + dx;
            let px_y = cy + dy;
            if px_x < 0 || px_x >= img_w || px_y < 0 || px_y >= img_h {
                continue;
            }
            let dist_sq = dx * dx + dy * dy;
            let on_cross = (dx == 0 || dy == 0) && dist_sq <= 64;
            let on_ring = (20..=36).contains(&dist_sq);
            if on_ring {
                *img.get_pixel_mut(px_x as u32, px_y as u32) = image::Rgb([255, 59, 48]);
            } else if on_cross {
                let color = if dist_sq <= 4 {
                    image::Rgb([255, 255, 255])
                } else {
                    image::Rgb([20, 20, 20])
                };
                *img.get_pixel_mut(px_x as u32, px_y as u32) = color;
            }
        }
    }
}

fn resolve_crop_rect(crop: CropRect, width: u32, height: u32) -> Result<AppliedCrop, String> {
    if !crop.x.is_finite()
        || !crop.y.is_finite()
        || !crop.width.is_finite()
        || !crop.height.is_finite()
        || crop.width <= 0.0
        || crop.height <= 0.0
    {
        return Err(
            "invalid crop rectangle: coordinates must be finite and width/height > 0".into(),
        );
    }
    let (raw_x, raw_y, raw_w, raw_h) = if crop.normalized {
        (
            crop.x * width as f32,
            crop.y * height as f32,
            crop.width * width as f32,
            crop.height * height as f32,
        )
    } else {
        (crop.x, crop.y, crop.width, crop.height)
    };
    let x = raw_x.max(0.0).floor() as u32;
    let y = raw_y.max(0.0).floor() as u32;
    if x >= width || y >= height {
        return Err("crop rectangle origin is outside screen bounds".into());
    }
    let w = (raw_w.round() as u32).max(1).min(width - x);
    let h = (raw_h.round() as u32).max(1).min(height - y);
    Ok(AppliedCrop {
        x,
        y,
        width: w,
        height: h,
    })
}

pub fn encode_nv12_screenshot_with_options(
    width: u32,
    height: u32,
    nv12_buf: &[u8],
    options: ScreenshotOptions,
    cursor_overlay: Option<&CursorOverlay>,
) -> Result<EncodedScreenshot, String> {
    validate_packed_nv12(width, height, nv12_buf)
        .ok_or_else(|| "invalid nv12 buffer size or zero dimensions".to_string())?;

    // Resolve crop BEFORE any colorspace conversion or RGB buffer allocation.
    let crop_applied = if let Some(crop) = options.crop {
        Some(resolve_crop_rect(crop, width, height)?)
    } else {
        None
    };
    let (crop_x, crop_y, crop_w, crop_h) = match &crop_applied {
        Some(c) => (c.x, c.y, c.width, c.height),
        None => (0, 0, width, height),
    };

    let (out_w, out_h) = if let Some(max_edge) = options.max_edge.filter(|edge| *edge > 0) {
        let clamped_edge = max_edge.min(MAX_SCREENSHOT_EDGE);
        let longest = crop_w.max(crop_h);
        if longest > clamped_edge {
            let scale = clamped_edge as f64 / longest as f64;
            (
                ((crop_w as f64 * scale).round() as u32).max(1),
                ((crop_h as f64 * scale).round() as u32).max(1),
            )
        } else {
            (crop_w, crop_h)
        }
    } else {
        (crop_w, crop_h)
    };

    let rgb = nv12_crop_scale_to_rgb(width, height, nv12_buf, crop_applied.clone(), out_w, out_h)
        .ok_or_else(|| "invalid nv12 buffer size or zero dimensions".to_string())?;
    let mut img = image::RgbImage::from_raw(out_w, out_h, rgb)
        .ok_or_else(|| "failed to construct RGB image buffer".to_string())?;

    if options.include_cursor {
        if let Some(overlay) = cursor_overlay {
            composite_cursor_rgba(
                &mut img, overlay, width, height, crop_x, crop_y, crop_w, crop_h,
            );
        }
    }
    let mut output = Vec::new();
    let mut cursor = Cursor::new(&mut output);
    let mime_type = match options.format {
        ScreenshotFormat::Png => {
            let encoder =
                PngEncoder::new_with_quality(&mut cursor, CompressionType::Fast, FilterType::Sub);
            encoder
                .write_image(img.as_raw(), out_w, out_h, ColorType::Rgb8.into())
                .map_err(|e| format!("failed to encode png: {e}"))?;
            "image/png"
        }
        ScreenshotFormat::Jpeg => {
            let quality = options
                .quality
                .unwrap_or(DEFAULT_JPEG_QUALITY)
                .clamp(1, 100);
            let mut encoder = JpegEncoder::new_with_quality(&mut cursor, quality);
            encoder
                .encode(img.as_raw(), out_w, out_h, ColorType::Rgb8.into())
                .map_err(|e| format!("failed to encode jpeg: {e}"))?;
            "image/jpeg"
        }
    };

    if output.len() > MAX_SCREENSHOT_RAW_BYTES {
        return Err(format!(
            "RD_SCREENSHOT_TOO_LARGE: encoded screenshot ({} bytes) exceeds {} byte cap; retry with format=jpeg or a smaller max_edge",
            output.len(),
            MAX_SCREENSHOT_RAW_BYTES
        ));
    }

    let bytes = output.len();
    let base64 = base64::prelude::BASE64_STANDARD.encode(&output);
    Ok(EncodedScreenshot {
        base64,
        format: options.format,
        mime_type,
        width: out_w,
        height: out_h,
        source_width: width,
        source_height: height,
        bytes,
        crop_applied,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMetadata {
    pub frame_id: u64,
    pub timestamp_ms: u64,
    pub age_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn to_down_event_type(self) -> InputEventType {
        match self {
            Self::Left => InputEventType::LeftMouseDown,
            Self::Right => InputEventType::RightMouseDown,
            Self::Middle => InputEventType::MiddleMouseDown,
        }
    }

    pub fn to_up_event_type(self) -> InputEventType {
        match self {
            Self::Left => InputEventType::LeftMouseUp,
            Self::Right => InputEventType::RightMouseUp,
            Self::Middle => InputEventType::MiddleMouseUp,
        }
    }

    pub fn to_drag_event_type(self) -> InputEventType {
        match self {
            Self::Left => InputEventType::LeftMouseDragged,
            Self::Right => InputEventType::RightMouseDragged,
            Self::Middle => InputEventType::LeftMouseDragged,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AgentAction {
    MouseMove {
        x: f32,
        y: f32,
        #[serde(default)]
        normalized: bool,
    },
    MouseDown {
        #[serde(default)]
        button: MouseButton,
    },
    MouseUp {
        #[serde(default)]
        button: MouseButton,
    },
    Click {
        x: f32,
        y: f32,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        count: u32,
        #[serde(default)]
        normalized: bool,
    },
    Drag {
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_drag_steps")]
        steps: u32,
        #[serde(default = "default_drag_duration")]
        duration_ms: u64,
        #[serde(default)]
        normalized: bool,
    },
    Scroll {
        dx: f32,
        dy: f32,
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
        #[serde(default)]
        normalized: bool,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    KeyPress {
        key: String,
        #[serde(default = "default_key_hold_ms")]
        hold_ms: u64,
    },
    Hotkey {
        keys: Vec<String>,
    },
    TypeText {
        text: String,
        #[serde(default = "default_type_delay_ms")]
        delay_ms: u64,
        #[serde(default)]
        paste_mode: bool,
    },
    ReleaseAll,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentInputError {
    UnknownKey(String),
    UnmappableKey(String),
    EmptyHotkey,
    InvalidCoordinates { x: f32, y: f32 },
    ActionTooLarge { max_events: usize },
}

impl fmt::Display for AgentInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKey(k) => write!(f, "unknown key name: '{k}'"),
            Self::UnmappableKey(k) => write!(f, "key has no host keycode mapping: '{k}'"),
            Self::EmptyHotkey => write!(f, "hotkey must contain at least one key"),
            Self::InvalidCoordinates { x, y } => {
                write!(f, "invalid non-finite coordinates ({x}, {y})")
            }
            Self::ActionTooLarge { max_events } => {
                write!(f, "action exceeds the {max_events}-event work limit")
            }
        }
    }
}

impl std::error::Error for AgentInputError {}

pub fn parse_key_name(name: &str) -> Result<(InputKey, Modifiers), AgentInputError> {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();

    match lower.as_str() {
        "shift" | "leftshift" | "rightshift" => {
            return Ok((InputKey::WindowsVirtualKey(0x10), Modifiers::SHIFT));
        }
        "ctrl" | "control" | "leftctrl" | "rightctrl" => {
            return Ok((InputKey::WindowsVirtualKey(0x11), Modifiers::CONTROL));
        }
        "alt" | "option" | "leftalt" | "rightalt" => {
            return Ok((InputKey::WindowsVirtualKey(0x12), Modifiers::OPTION));
        }
        "super" | "win" | "windows" | "cmd" | "command" | "meta" => {
            return Ok((InputKey::WindowsVirtualKey(0x5B), Modifiers::COMMAND));
        }
        "capslock" => {
            return Ok((InputKey::WindowsVirtualKey(0x14), Modifiers::CAPS_LOCK));
        }
        _ => {}
    }

    let vk = match lower.as_str() {
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "tab" => 0x09,
        "space" | " " => 0x20,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "arrowup" | "up" => 0x26,
        "arrowdown" | "down" => 0x28,
        "arrowleft" | "left" => 0x25,
        "arrowright" | "right" => 0x27,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        "-" | "minus" => 0xBD,
        "=" | "equal" => 0xBB,
        "[" | "bracketleft" => 0xDB,
        "]" | "bracketright" => 0xDD,
        "\\" | "backslash" => 0xDC,
        ";" | "semicolon" => 0xBA,
        "'" | "quote" => 0xDE,
        "," | "comma" => 0xBC,
        "." | "period" => 0xBE,
        "/" | "slash" => 0xBF,
        "`" | "grave" => 0xC0,
        _ => {
            if trimmed.len() == 1 {
                let ch = trimmed.chars().next().unwrap();
                if ch.is_ascii_alphabetic() {
                    let upper = ch.to_ascii_uppercase() as u16;
                    let is_upper = ch.is_ascii_uppercase();
                    let mods = if is_upper {
                        Modifiers::SHIFT
                    } else {
                        Modifiers::empty()
                    };
                    return Ok((InputKey::WindowsVirtualKey(upper), mods));
                } else if ch.is_ascii_digit() {
                    return Ok((InputKey::WindowsVirtualKey(ch as u16), Modifiers::empty()));
                }
            }
            return Err(AgentInputError::UnknownKey(name.to_string()));
        }
    };

    Ok((InputKey::WindowsVirtualKey(vk), Modifiers::empty()))
}

pub fn parse_hotkey_string(hotkey: &str) -> Result<(InputKey, Modifiers), AgentInputError> {
    let parts: Vec<&str> = hotkey
        .split('+')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err(AgentInputError::EmptyHotkey);
    }

    let mut combined_modifiers = Modifiers::empty();
    let mut target_key = None;

    for (i, part) in parts.iter().enumerate() {
        let is_last = i == parts.len() - 1;
        let (key, mods) = parse_key_name(part)?;
        if is_last {
            target_key = Some(key);
            combined_modifiers |= mods;
        } else if mods == Modifiers::empty() {
            combined_modifiers |= match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => Modifiers::CONTROL,
                "alt" | "opt" | "option" => Modifiers::OPTION,
                "shift" => Modifiers::SHIFT,
                "super" | "win" | "cmd" | "command" => Modifiers::COMMAND,
                _ => return Err(AgentInputError::UnknownKey(part.to_string())),
            };
        } else {
            combined_modifiers |= mods;
        }
    }

    let key = target_key.ok_or(AgentInputError::EmptyHotkey)?;
    Ok((key, combined_modifiers))
}

/// Resolves a parsed key to its host keycode, failing explicitly when no mapping exists.
///
/// A missing mapping must never fall back to `0`: that is the macOS keycode for `A`.
pub(crate) fn split_utf16_unit_chunks(text: &str, max_units: usize) -> Vec<&str> {
    if text.is_empty() || max_units == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut units = 0;
    for (idx, ch) in text.char_indices() {
        let ch_units = ch.len_utf16();
        if units > 0 && units + ch_units > max_units {
            chunks.push(&text[start..idx]);
            start = idx;
            units = 0;
        }
        units += ch_units;
    }
    if start < text.len() {
        chunks.push(&text[start..]);
    }
    chunks
}

/// How many leading characters of a typed `text` the first `events` input events delivered.
/// A mapped ASCII key is a down and an up, and its down already types it; any other character
/// is one event per UTF-16 unit.
pub(crate) fn typed_chars_delivered(text: &str, events: usize) -> usize {
    let mut used = 0;
    text.chars()
        .take_while(|ch| {
            let (cost, needed) = match synthesize_ascii_char(*ch) {
                Some((key, _)) if crate::input::InputKeyMap::to_macos(key).is_some() => (2, 1),
                Some(_) => (0, 0),
                None => (ch.len_utf16(), ch.len_utf16()),
            };
            let delivered = used + needed <= events;
            used += cost;
            delivered
        })
        .count()
}

fn require_macos_keycode(key: InputKey, name: &str) -> Result<u16, AgentInputError> {
    crate::input::InputKeyMap::to_macos(key)
        .ok_or_else(|| AgentInputError::UnmappableKey(name.to_string()))
}

pub fn normalize_agent_coordinates(
    x: f32,
    y: f32,
    normalized: bool,
    host_width: f32,
    host_height: f32,
) -> Result<(f32, f32), AgentInputError> {
    if !x.is_finite() || !y.is_finite() {
        return Err(AgentInputError::InvalidCoordinates { x, y });
    }

    if normalized {
        let norm_x = x.clamp(0.0, 1.0);
        let norm_y = (1.0 - y).clamp(0.0, 1.0);
        Ok((norm_x, norm_y))
    } else {
        if host_width <= 0.0 || host_height <= 0.0 {
            return Ok((0.0, 0.0));
        }
        let norm_x = (x / host_width).clamp(0.0, 1.0);
        let norm_y = (1.0 - (y / host_height)).clamp(0.0, 1.0);
        Ok((norm_x, norm_y))
    }
}

pub fn synthesize_ascii_char(ch: char) -> Option<(InputKey, Modifiers)> {
    if ch.is_ascii_alphabetic() {
        let vk = ch.to_ascii_uppercase() as u16;
        let mods = if ch.is_ascii_uppercase() {
            Modifiers::SHIFT
        } else {
            Modifiers::empty()
        };
        Some((InputKey::WindowsVirtualKey(vk), mods))
    } else if ch.is_ascii_digit() {
        Some((InputKey::WindowsVirtualKey(ch as u16), Modifiers::empty()))
    } else {
        match ch {
            ' ' => Some((InputKey::WindowsVirtualKey(0x20), Modifiers::empty())),
            '\n' | '\r' => Some((InputKey::WindowsVirtualKey(0x0D), Modifiers::empty())),
            '\t' => Some((InputKey::WindowsVirtualKey(0x09), Modifiers::empty())),
            '-' => Some((InputKey::WindowsVirtualKey(0xBD), Modifiers::empty())),
            '_' => Some((InputKey::WindowsVirtualKey(0xBD), Modifiers::SHIFT)),
            '=' => Some((InputKey::WindowsVirtualKey(0xBB), Modifiers::empty())),
            '+' => Some((InputKey::WindowsVirtualKey(0xBB), Modifiers::SHIFT)),
            '[' => Some((InputKey::WindowsVirtualKey(0xDB), Modifiers::empty())),
            '{' => Some((InputKey::WindowsVirtualKey(0xDB), Modifiers::SHIFT)),
            ']' => Some((InputKey::WindowsVirtualKey(0xDD), Modifiers::empty())),
            '}' => Some((InputKey::WindowsVirtualKey(0xDD), Modifiers::SHIFT)),
            '\\' => Some((InputKey::WindowsVirtualKey(0xDC), Modifiers::empty())),
            '|' => Some((InputKey::WindowsVirtualKey(0xDC), Modifiers::SHIFT)),
            ';' => Some((InputKey::WindowsVirtualKey(0xBA), Modifiers::empty())),
            ':' => Some((InputKey::WindowsVirtualKey(0xBA), Modifiers::SHIFT)),
            '\'' => Some((InputKey::WindowsVirtualKey(0xDE), Modifiers::empty())),
            '"' => Some((InputKey::WindowsVirtualKey(0xDE), Modifiers::SHIFT)),
            ',' => Some((InputKey::WindowsVirtualKey(0xBC), Modifiers::empty())),
            '<' => Some((InputKey::WindowsVirtualKey(0xBC), Modifiers::SHIFT)),
            '.' => Some((InputKey::WindowsVirtualKey(0xBE), Modifiers::empty())),
            '>' => Some((InputKey::WindowsVirtualKey(0xBE), Modifiers::SHIFT)),
            '/' => Some((InputKey::WindowsVirtualKey(0xBF), Modifiers::empty())),
            '?' => Some((InputKey::WindowsVirtualKey(0xBF), Modifiers::SHIFT)),
            '`' => Some((InputKey::WindowsVirtualKey(0xC0), Modifiers::empty())),
            '~' => Some((InputKey::WindowsVirtualKey(0xC0), Modifiers::SHIFT)),
            '!' => Some((InputKey::WindowsVirtualKey(0x31), Modifiers::SHIFT)),
            '@' => Some((InputKey::WindowsVirtualKey(0x32), Modifiers::SHIFT)),
            '#' => Some((InputKey::WindowsVirtualKey(0x33), Modifiers::SHIFT)),
            '$' => Some((InputKey::WindowsVirtualKey(0x34), Modifiers::SHIFT)),
            '%' => Some((InputKey::WindowsVirtualKey(0x35), Modifiers::SHIFT)),
            '^' => Some((InputKey::WindowsVirtualKey(0x36), Modifiers::SHIFT)),
            '&' => Some((InputKey::WindowsVirtualKey(0x37), Modifiers::SHIFT)),
            '*' => Some((InputKey::WindowsVirtualKey(0x38), Modifiers::SHIFT)),
            '(' => Some((InputKey::WindowsVirtualKey(0x39), Modifiers::SHIFT)),
            ')' => Some((InputKey::WindowsVirtualKey(0x30), Modifiers::SHIFT)),
            _ => None,
        }
    }
}

pub struct InputStateTracker {
    active_buttons: HashSet<MouseButton>,
    active_keys: HashSet<u16>,
    /// Modifier bits each held key contributed, so releases can recompute the active set.
    key_modifiers: HashMap<u16, Modifiers>,
    active_modifiers: Modifiers,
    last_action_at: Instant,
    hold_timeout: Duration,
}

impl Default for InputStateTracker {
    fn default() -> Self {
        Self {
            active_buttons: HashSet::new(),
            active_keys: HashSet::new(),
            key_modifiers: HashMap::new(),
            active_modifiers: Modifiers::empty(),
            last_action_at: Instant::now(),
            hold_timeout: Duration::from_millis(5000),
        }
    }
}

impl InputStateTracker {
    pub fn new(hold_timeout: Duration) -> Self {
        Self {
            hold_timeout,
            ..Default::default()
        }
    }

    pub fn record_button_down(&mut self, button: MouseButton) {
        self.active_buttons.insert(button);
        self.last_action_at = Instant::now();
    }

    pub fn record_button_up(&mut self, button: MouseButton) {
        self.active_buttons.remove(&button);
        self.last_action_at = Instant::now();
    }

    pub fn record_key_down(&mut self, key_code: u16, modifiers: Modifiers) {
        self.active_keys.insert(key_code);
        *self
            .key_modifiers
            .entry(key_code)
            .or_insert(Modifiers::empty()) |= modifiers;
        self.active_modifiers |= modifiers;
        self.last_action_at = Instant::now();
    }

    pub fn record_key_up(&mut self, key_code: u16) {
        self.active_keys.remove(&key_code);
        self.key_modifiers.remove(&key_code);
        self.active_modifiers = self
            .key_modifiers
            .values()
            .fold(Modifiers::empty(), |acc, mods| acc | *mods);
        self.last_action_at = Instant::now();
    }

    pub fn is_empty(&self) -> bool {
        self.active_buttons.is_empty()
            && self.active_keys.is_empty()
            && self.active_modifiers == Modifiers::empty()
    }

    pub fn clear(&mut self) {
        self.active_buttons.clear();
        self.active_keys.clear();
        self.key_modifiers.clear();
        self.active_modifiers = Modifiers::empty();
        self.last_action_at = Instant::now();
    }

    pub fn release_all(&mut self, current_x: f32, current_y: f32) -> Vec<InputEvent> {
        let mut events = Vec::new();

        for button in self.active_buttons.drain() {
            events.push(InputEvent {
                event_type: button.to_up_event_type(),
                x: current_x,
                y: current_y,
                key_code: 0,
                modifiers: self.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }

        for key_code in self.active_keys.drain() {
            events.push(InputEvent {
                event_type: InputEventType::KeyUp,
                x: current_x,
                y: current_y,
                key_code,
                modifiers: self.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }

        self.key_modifiers.clear();
        self.active_modifiers = Modifiers::empty();

        events.push(InputEvent {
            event_type: InputEventType::Reset,
            x: current_x,
            y: current_y,
            key_code: 0,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        });

        self.last_action_at = Instant::now();
        events
    }

    pub fn check_timeout(&mut self, current_x: f32, current_y: f32) -> Option<Vec<InputEvent>> {
        if self.is_timed_out() {
            Some(self.release_all(current_x, current_y))
        } else {
            None
        }
    }

    /// Non-destructive timeout probe, so detection can be separated from the release itself.
    pub fn is_timed_out(&self) -> bool {
        !self.is_empty() && self.last_action_at.elapsed() > self.hold_timeout
    }

    /// Backdates the activity clock so a failed release is retried on the next watchdog tick
    /// instead of waiting a full hold timeout again.
    pub fn mark_release_failed(&mut self) {
        self.last_action_at = Instant::now()
            .checked_sub(self.hold_timeout + Duration::from_millis(1))
            .unwrap_or_else(Instant::now);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputStep {
    Event(InputEvent),
    /// Bulk UTF-8 text delivered via `ControlMessage::UnicodeText` (with legacy fallback).
    UnicodeText(String),
    /// Writes `text` to the host clipboard and triggers OS paste (Cmd+V on macOS, Ctrl+V elsewhere).
    ClipboardPaste(String),
    /// Pacing pause between events (clamped to prevent unbounded stalls).
    Sleep(Duration),
}

pub fn convert_agent_action_to_steps(
    action: &AgentAction,
    tracker: &mut InputStateTracker,
    current_pos: &mut (f32, f32),
    host_width: f32,
    host_height: f32,
    host_is_macos: bool,
) -> Result<Vec<InputStep>, AgentInputError> {
    const MAX_ACTION_EVENTS: usize = 4096;
    let mut steps = Vec::new();
    match action {
        AgentAction::Drag {
            start_x,
            start_y,
            end_x,
            end_y,
            button,
            steps: drag_steps,
            duration_ms,
            normalized,
        } => {
            let step_count = (*drag_steps).max(1);
            if u64::from(step_count) + 3 > MAX_ACTION_EVENTS as u64 {
                return Err(AgentInputError::ActionTooLarge {
                    max_events: MAX_ACTION_EVENTS,
                });
            }
            let (sx, sy) = normalize_agent_coordinates(
                *start_x,
                *start_y,
                *normalized,
                host_width,
                host_height,
            )?;
            let (ex, ey) =
                normalize_agent_coordinates(*end_x, *end_y, *normalized, host_width, host_height)?;
            let total_dur = (*duration_ms).min(MAX_DRAG_DURATION_MS);
            let per_step = if total_dur > 0 {
                Duration::from_millis((total_dur / u64::from(step_count)).max(1))
            } else {
                Duration::ZERO
            };

            *current_pos = (sx, sy);
            steps.push(InputStep::Event(InputEvent {
                event_type: InputEventType::MouseMove,
                x: sx,
                y: sy,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            }));
            tracker.record_button_down(*button);
            steps.push(InputStep::Event(InputEvent {
                event_type: button.to_down_event_type(),
                x: sx,
                y: sy,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            }));
            let drag_event_type = button.to_drag_event_type();
            for i in 1..=step_count {
                if !per_step.is_zero() {
                    steps.push(InputStep::Sleep(per_step));
                }
                let t = i as f32 / step_count as f32;
                let cur_x = sx + (ex - sx) * t;
                let cur_y = sy + (ey - sy) * t;
                *current_pos = (cur_x, cur_y);
                steps.push(InputStep::Event(InputEvent {
                    event_type: drag_event_type,
                    x: cur_x,
                    y: cur_y,
                    key_code: 0,
                    modifiers: tracker.active_modifiers,
                    scroll_dx: 0.0,
                    scroll_dy: 0.0,
                }));
            }
            tracker.record_button_up(*button);
            steps.push(InputStep::Event(InputEvent {
                event_type: button.to_up_event_type(),
                x: ex,
                y: ey,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            }));
        }
        AgentAction::KeyPress { key, hold_ms } => {
            let (k, mods) = parse_key_name(key)?;
            let macos_code = require_macos_keycode(k, key)?;
            let combined_mods = mods | tracker.active_modifiers;
            let hold = (*hold_ms).min(MAX_KEY_HOLD_MS);
            steps.push(InputStep::Event(InputEvent {
                event_type: InputEventType::KeyDown,
                x: current_pos.0,
                y: current_pos.1,
                key_code: macos_code,
                modifiers: combined_mods,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            }));
            if hold > 0 {
                steps.push(InputStep::Sleep(Duration::from_millis(hold)));
            }
            steps.push(InputStep::Event(InputEvent {
                event_type: InputEventType::KeyUp,
                x: current_pos.0,
                y: current_pos.1,
                key_code: macos_code,
                modifiers: combined_mods,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            }));
        }
        AgentAction::TypeText {
            text,
            delay_ms,
            paste_mode,
        } => {
            if *paste_mode {
                if !text.is_empty() {
                    steps.push(InputStep::ClipboardPaste(text.clone()));
                    let paste_mod = if host_is_macos {
                        Modifiers::COMMAND
                    } else {
                        Modifiers::CONTROL
                    };
                    let v_code =
                        require_macos_keycode(InputKey::WindowsVirtualKey(b'V' as u16), "v")?;
                    steps.push(InputStep::Sleep(Duration::from_millis(30)));
                    steps.push(InputStep::Event(InputEvent {
                        event_type: InputEventType::KeyDown,
                        x: current_pos.0,
                        y: current_pos.1,
                        key_code: v_code,
                        modifiers: paste_mod,
                        scroll_dx: 0.0,
                        scroll_dy: 0.0,
                    }));
                    steps.push(InputStep::Event(InputEvent {
                        event_type: InputEventType::KeyUp,
                        x: current_pos.0,
                        y: current_pos.1,
                        key_code: v_code,
                        modifiers: paste_mod,
                        scroll_dx: 0.0,
                        scroll_dy: 0.0,
                    }));
                }
            } else {
                let char_count = text.chars().take(MAX_ACTION_EVENTS / 2 + 1).count();
                if char_count * 2 > MAX_ACTION_EVENTS {
                    return Err(AgentInputError::ActionTooLarge {
                        max_events: MAX_ACTION_EVENTS,
                    });
                }
                let per_char_delay = (*delay_ms).min(MAX_TYPE_DELAY_MS);
                let mut total_sleep_ms = 0u64;
                let mut unicode_run = String::new();
                let flush_unicode = |run: &mut String, out: &mut Vec<InputStep>| {
                    out.extend(
                        split_utf16_unit_chunks(run, INPUT_BATCH_EVENTS)
                            .into_iter()
                            .map(|chunk| InputStep::UnicodeText(chunk.to_owned())),
                    );
                    run.clear();
                };
                for ch in text.chars() {
                    if let Some((k, mods)) = synthesize_ascii_char(ch) {
                        flush_unicode(&mut unicode_run, &mut steps);
                        if let Some(macos_code) = crate::input::InputKeyMap::to_macos(k) {
                            steps.push(InputStep::Event(InputEvent {
                                event_type: InputEventType::KeyDown,
                                x: current_pos.0,
                                y: current_pos.1,
                                key_code: macos_code,
                                modifiers: mods,
                                scroll_dx: 0.0,
                                scroll_dy: 0.0,
                            }));
                            steps.push(InputStep::Event(InputEvent {
                                event_type: InputEventType::KeyUp,
                                x: current_pos.0,
                                y: current_pos.1,
                                key_code: macos_code,
                                modifiers: mods,
                                scroll_dx: 0.0,
                                scroll_dy: 0.0,
                            }));
                            if per_char_delay > 0
                                && total_sleep_ms.saturating_add(per_char_delay)
                                    <= MAX_TOTAL_STEP_DELAY_MS
                            {
                                total_sleep_ms += per_char_delay;
                                steps.push(InputStep::Sleep(Duration::from_millis(per_char_delay)));
                            }
                        }
                    } else {
                        unicode_run.push(ch);
                    }
                }
                flush_unicode(&mut unicode_run, &mut steps);
            }
        }
        other => {
            let events = convert_agent_action_to_events(
                other,
                tracker,
                current_pos,
                host_width,
                host_height,
            )?;
            steps.extend(events.into_iter().map(InputStep::Event));
        }
    }
    Ok(steps)
}

pub fn convert_agent_action_to_events(
    action: &AgentAction,
    tracker: &mut InputStateTracker,
    current_pos: &mut (f32, f32),
    host_width: f32,
    host_height: f32,
) -> Result<Vec<InputEvent>, AgentInputError> {
    const MAX_ACTION_EVENTS: usize = 4096;
    let event_bound = match action {
        AgentAction::Click { count, .. } => u64::from((*count).max(1)) * 2 + 1,
        AgentAction::Drag { steps, .. } => u64::from((*steps).max(1)) + 3,
        AgentAction::TypeText { text, .. } => {
            text.chars().take(MAX_ACTION_EVENTS / 2 + 1).count() as u64 * 2
        }
        _ => 0,
    };
    if event_bound > MAX_ACTION_EVENTS as u64 {
        return Err(AgentInputError::ActionTooLarge {
            max_events: MAX_ACTION_EVENTS,
        });
    }
    let mut events = Vec::new();

    match action {
        AgentAction::MouseMove { x, y, normalized } => {
            let (wire_x, wire_y) =
                normalize_agent_coordinates(*x, *y, *normalized, host_width, host_height)?;
            *current_pos = (wire_x, wire_y);
            events.push(InputEvent {
                event_type: InputEventType::MouseMove,
                x: wire_x,
                y: wire_y,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }
        AgentAction::MouseDown { button } => {
            tracker.record_button_down(*button);
            events.push(InputEvent {
                event_type: button.to_down_event_type(),
                x: current_pos.0,
                y: current_pos.1,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }
        AgentAction::MouseUp { button } => {
            tracker.record_button_up(*button);
            events.push(InputEvent {
                event_type: button.to_up_event_type(),
                x: current_pos.0,
                y: current_pos.1,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }
        AgentAction::Click {
            x,
            y,
            button,
            count,
            normalized,
        } => {
            let (wire_x, wire_y) =
                normalize_agent_coordinates(*x, *y, *normalized, host_width, host_height)?;
            *current_pos = (wire_x, wire_y);
            events.push(InputEvent {
                event_type: InputEventType::MouseMove,
                x: wire_x,
                y: wire_y,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
            for _ in 0..*count {
                events.push(InputEvent {
                    event_type: button.to_down_event_type(),
                    x: wire_x,
                    y: wire_y,
                    key_code: 0,
                    modifiers: tracker.active_modifiers,
                    scroll_dx: 0.0,
                    scroll_dy: 0.0,
                });
                events.push(InputEvent {
                    event_type: button.to_up_event_type(),
                    x: wire_x,
                    y: wire_y,
                    key_code: 0,
                    modifiers: tracker.active_modifiers,
                    scroll_dx: 0.0,
                    scroll_dy: 0.0,
                });
            }
        }
        AgentAction::Drag {
            start_x,
            start_y,
            end_x,
            end_y,
            button,
            steps,
            normalized,
            ..
        } => {
            let (sx, sy) = normalize_agent_coordinates(
                *start_x,
                *start_y,
                *normalized,
                host_width,
                host_height,
            )?;
            let (ex, ey) =
                normalize_agent_coordinates(*end_x, *end_y, *normalized, host_width, host_height)?;

            *current_pos = (sx, sy);
            events.push(InputEvent {
                event_type: InputEventType::MouseMove,
                x: sx,
                y: sy,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });

            tracker.record_button_down(*button);
            events.push(InputEvent {
                event_type: button.to_down_event_type(),
                x: sx,
                y: sy,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });

            let step_count = (*steps).max(1);
            let drag_event_type = button.to_drag_event_type();
            for i in 1..=step_count {
                let t = i as f32 / step_count as f32;
                let cur_x = sx + (ex - sx) * t;
                let cur_y = sy + (ey - sy) * t;
                *current_pos = (cur_x, cur_y);
                events.push(InputEvent {
                    event_type: drag_event_type,
                    x: cur_x,
                    y: cur_y,
                    key_code: 0,
                    modifiers: tracker.active_modifiers,
                    scroll_dx: 0.0,
                    scroll_dy: 0.0,
                });
            }

            tracker.record_button_up(*button);
            events.push(InputEvent {
                event_type: button.to_up_event_type(),
                x: ex,
                y: ey,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }
        AgentAction::Scroll {
            dx,
            dy,
            x,
            y,
            normalized,
        } => {
            if let (Some(px), Some(py)) = (x, y) {
                let (wx, wy) =
                    normalize_agent_coordinates(*px, *py, *normalized, host_width, host_height)?;
                *current_pos = (wx, wy);
            }
            events.push(InputEvent {
                event_type: InputEventType::ScrollWheel,
                x: current_pos.0,
                y: current_pos.1,
                key_code: 0,
                modifiers: tracker.active_modifiers,
                scroll_dx: *dx,
                scroll_dy: *dy,
            });
        }
        AgentAction::KeyDown { key } => {
            let (k, mods) = parse_key_name(key)?;
            let macos_code = require_macos_keycode(k, key)?;
            tracker.record_key_down(macos_code, mods);
            events.push(InputEvent {
                event_type: InputEventType::KeyDown,
                x: current_pos.0,
                y: current_pos.1,
                key_code: macos_code,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }
        AgentAction::KeyUp { key } => {
            let (k, _) = parse_key_name(key)?;
            let macos_code = require_macos_keycode(k, key)?;
            tracker.record_key_up(macos_code);
            events.push(InputEvent {
                event_type: InputEventType::KeyUp,
                x: current_pos.0,
                y: current_pos.1,
                key_code: macos_code,
                modifiers: tracker.active_modifiers,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }
        AgentAction::KeyPress { key, .. } => {
            let (k, mods) = parse_key_name(key)?;
            let macos_code = require_macos_keycode(k, key)?;
            let combined_mods = mods | tracker.active_modifiers;
            events.push(InputEvent {
                event_type: InputEventType::KeyDown,
                x: current_pos.0,
                y: current_pos.1,
                key_code: macos_code,
                modifiers: combined_mods,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
            events.push(InputEvent {
                event_type: InputEventType::KeyUp,
                x: current_pos.0,
                y: current_pos.1,
                key_code: macos_code,
                modifiers: combined_mods,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }
        AgentAction::Hotkey { keys } => {
            let combined = keys.join("+");
            let (k, mods) = parse_hotkey_string(&combined)?;
            let macos_code = require_macos_keycode(k, &combined)?;
            let combined_mods = mods | tracker.active_modifiers;
            events.push(InputEvent {
                event_type: InputEventType::KeyDown,
                x: current_pos.0,
                y: current_pos.1,
                key_code: macos_code,
                modifiers: combined_mods,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
            events.push(InputEvent {
                event_type: InputEventType::KeyUp,
                x: current_pos.0,
                y: current_pos.1,
                key_code: macos_code,
                modifiers: combined_mods,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            });
        }
        AgentAction::TypeText { text, .. } => {
            for ch in text.chars() {
                if let Some((k, mods)) = synthesize_ascii_char(ch) {
                    if let Some(macos_code) = crate::input::InputKeyMap::to_macos(k) {
                        events.push(InputEvent {
                            event_type: InputEventType::KeyDown,
                            x: current_pos.0,
                            y: current_pos.1,
                            key_code: macos_code,
                            modifiers: mods,
                            scroll_dx: 0.0,
                            scroll_dy: 0.0,
                        });
                        events.push(InputEvent {
                            event_type: InputEventType::KeyUp,
                            x: current_pos.0,
                            y: current_pos.1,
                            key_code: macos_code,
                            modifiers: mods,
                            scroll_dx: 0.0,
                            scroll_dy: 0.0,
                        });
                    }
                } else {
                    // Non-ASCII character: convert to UTF-16 code units and emit UnicodeChar events
                    let mut utf16_buf = [0u16; 2];
                    let len = ch.encode_utf16(&mut utf16_buf).len();
                    for code_unit in &utf16_buf[..len] {
                        events.push(InputEvent::unicode_char(
                            *code_unit,
                            current_pos.0,
                            current_pos.1,
                        ));
                    }
                }
            }
        }
        AgentAction::ReleaseAll => {
            events.extend(tracker.release_all(current_pos.0, current_pos.1));
        }
    }

    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_release_is_retried_on_the_next_timeout_check() {
        let mut tracker = InputStateTracker::new(Duration::from_secs(60));
        tracker.record_key_down(0x3b, Modifiers::CONTROL);
        assert!(!tracker.is_timed_out(), "fresh hold is not timed out");
        // A failed release keeps the held state and demands an immediate retry.
        tracker.mark_release_failed();
        assert!(
            tracker.is_timed_out(),
            "a failed release must be retried without waiting another hold timeout"
        );
        assert!(!tracker.is_empty());
    }

    #[test]
    fn function_keys_map_to_distinct_host_keycodes() {
        let a_keycode = crate::input::InputKeyMap::to_macos(InputKey::WindowsVirtualKey(0x41))
            .expect("letter A must map");
        assert_eq!(a_keycode, 0x00);

        let (f5_key, _) = parse_key_name("f5").unwrap();
        let f5_code = require_macos_keycode(f5_key, "f5").expect("f5 must map");
        assert_ne!(
            f5_code, a_keycode,
            "F5 must not collapse onto the macOS 'A' keycode"
        );
        assert_eq!(f5_code, 0x60);

        let mut seen = HashSet::new();
        for (name, expected) in [
            ("f1", 0x7au16),
            ("f2", 0x78),
            ("f3", 0x63),
            ("f4", 0x76),
            ("f5", 0x60),
            ("f6", 0x61),
            ("f7", 0x62),
            ("f8", 0x64),
            ("f9", 0x65),
            ("f10", 0x6d),
            ("f11", 0x67),
            ("f12", 0x6f),
        ] {
            let (key, _) = parse_key_name(name).unwrap();
            let code = require_macos_keycode(key, name).expect("function key must map");
            assert_eq!(code, expected, "{name} mapped to unexpected keycode");
            assert!(
                seen.insert(code),
                "{name} keycode collides with another key"
            );
        }
    }

    #[test]
    fn key_up_clears_only_that_keys_modifiers() {
        let mut tracker = InputStateTracker::default();
        let mut position = (0.5, 0.5);

        let down = convert_agent_action_to_events(
            &AgentAction::KeyDown { key: "ctrl".into() },
            &mut tracker,
            &mut position,
            800.0,
            600.0,
        )
        .unwrap();
        assert!(down[0].modifiers.contains(Modifiers::CONTROL));

        convert_agent_action_to_events(
            &AgentAction::KeyUp { key: "ctrl".into() },
            &mut tracker,
            &mut position,
            800.0,
            600.0,
        )
        .unwrap();
        assert_eq!(tracker.active_modifiers, Modifiers::empty());

        let c_down = convert_agent_action_to_events(
            &AgentAction::KeyDown { key: "c".into() },
            &mut tracker,
            &mut position,
            800.0,
            600.0,
        )
        .unwrap();
        assert!(
            !c_down[0].modifiers.contains(Modifiers::CONTROL),
            "released ctrl must not leak into later key events"
        );
    }

    #[test]
    fn key_up_retains_modifiers_owned_by_other_held_keys() {
        let mut tracker = InputStateTracker::default();
        tracker.record_key_down(0x3b, Modifiers::CONTROL);
        tracker.record_key_down(0x38, Modifiers::SHIFT);
        tracker.record_key_up(0x3b);
        assert_eq!(tracker.active_modifiers, Modifiers::SHIFT);
        tracker.record_key_up(0x38);
        assert_eq!(tracker.active_modifiers, Modifiers::empty());
        assert!(tracker.is_empty());
    }

    #[test]
    fn parses_standard_key_names_and_modifiers() {
        let (key, mods) = parse_key_name("Enter").unwrap();
        assert_eq!(key, InputKey::WindowsVirtualKey(0x0D));
        assert_eq!(mods, Modifiers::empty());

        let (key, mods) = parse_key_name("Ctrl").unwrap();
        assert_eq!(key, InputKey::WindowsVirtualKey(0x11));
        assert_eq!(mods, Modifiers::CONTROL);

        let (key, mods) = parse_key_name("a").unwrap();
        assert_eq!(key, InputKey::WindowsVirtualKey(0x41));
        assert_eq!(mods, Modifiers::empty());

        let (key, mods) = parse_key_name("A").unwrap();
        assert_eq!(key, InputKey::WindowsVirtualKey(0x41));
        assert_eq!(mods, Modifiers::SHIFT);
    }

    #[test]
    fn parses_hotkey_combinations() {
        let (key, mods) = parse_hotkey_string("Ctrl+Shift+T").unwrap();
        assert_eq!(key, InputKey::WindowsVirtualKey(0x54));
        assert!(mods.contains(Modifiers::CONTROL));
        assert!(mods.contains(Modifiers::SHIFT));

        let (key, mods) = parse_hotkey_string("Super+Return").unwrap();
        assert_eq!(key, InputKey::WindowsVirtualKey(0x0D));
        assert!(mods.contains(Modifiers::COMMAND));

        assert!(matches!(
            parse_hotkey_string(""),
            Err(AgentInputError::EmptyHotkey)
        ));
        assert!(matches!(
            parse_hotkey_string("InvalidKey123"),
            Err(AgentInputError::UnknownKey(_))
        ));
    }

    #[test]
    fn normalizes_coordinates_with_y_flip() {
        let (x, y) = normalize_agent_coordinates(0.5, 0.25, true, 1920.0, 1080.0).unwrap();
        assert_eq!((x, y), (0.5, 0.75));

        let (x, y) = normalize_agent_coordinates(960.0, 270.0, false, 1920.0, 1080.0).unwrap();
        assert_eq!((x, y), (0.5, 0.75));

        assert!(normalize_agent_coordinates(f32::NAN, 0.0, true, 1920.0, 1080.0).is_err());
    }

    #[test]
    fn synthesizes_ascii_characters() {
        let (key, mods) = synthesize_ascii_char('H').unwrap();
        assert_eq!(key, InputKey::WindowsVirtualKey(0x48));
        assert_eq!(mods, Modifiers::SHIFT);

        let (key, mods) = synthesize_ascii_char('e').unwrap();
        assert_eq!(key, InputKey::WindowsVirtualKey(0x45));
        assert_eq!(mods, Modifiers::empty());

        let (key, mods) = synthesize_ascii_char('@').unwrap();
        assert_eq!(key, InputKey::WindowsVirtualKey(0x32));
        assert_eq!(mods, Modifiers::SHIFT);
    }

    #[test]
    fn tracker_records_and_releases_all() {
        let mut tracker = InputStateTracker::new(Duration::from_millis(50));
        assert!(tracker.is_empty());

        tracker.record_button_down(MouseButton::Left);
        tracker.record_key_down(0x41, Modifiers::CONTROL);
        assert!(!tracker.is_empty());

        let release_events = tracker.release_all(0.5, 0.5);
        assert!(tracker.is_empty());
        assert_eq!(release_events.len(), 3);
        assert!(release_events
            .iter()
            .any(|e| e.event_type == InputEventType::LeftMouseUp));
        assert!(release_events
            .iter()
            .any(|e| e.event_type == InputEventType::KeyUp));
        assert!(release_events
            .iter()
            .any(|e| e.event_type == InputEventType::Reset));
    }

    #[test]
    fn converts_actions_to_wire_input_events() {
        let mut tracker = InputStateTracker::default();
        let mut current_pos = (0.0, 0.0);

        let click = AgentAction::Click {
            x: 100.0,
            y: 200.0,
            button: MouseButton::Left,
            count: 1,
            normalized: false,
        };
        let events =
            convert_agent_action_to_events(&click, &mut tracker, &mut current_pos, 1000.0, 1000.0)
                .unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].event_type, InputEventType::MouseMove);
        assert_eq!(events[1].event_type, InputEventType::LeftMouseDown);
        assert_eq!(events[2].event_type, InputEventType::LeftMouseUp);

        let hotkey = AgentAction::Hotkey {
            keys: vec!["Ctrl".into(), "c".into()],
        };
        let events =
            convert_agent_action_to_events(&hotkey, &mut tracker, &mut current_pos, 1000.0, 1000.0)
                .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, InputEventType::KeyDown);
        assert_eq!(events[1].event_type, InputEventType::KeyUp);
        assert!(events[0].modifiers.contains(Modifiers::CONTROL));

        let type_text = AgentAction::TypeText {
            text: "ls".into(),
            delay_ms: 0,
            paste_mode: false,
        };
        let events = convert_agent_action_to_events(
            &type_text,
            &mut tracker,
            &mut current_pos,
            1000.0,
            1000.0,
        )
        .unwrap();
        assert_eq!(events.len(), 4);
    }

    fn assert_action_budget_rejected(action: AgentAction) {
        let mut tracker = InputStateTracker::default();
        tracker.record_key_down(56, Modifiers::SHIFT);
        let before_keys = tracker.active_keys.clone();
        let before_buttons = tracker.active_buttons.clone();
        let before_modifiers = tracker.active_modifiers;
        let before_action_at = tracker.last_action_at;
        let mut position = (0.25, 0.75);
        let result =
            convert_agent_action_to_events(&action, &mut tracker, &mut position, 800.0, 600.0);
        eprintln!(
            "over-budget action returned event count: {:?}",
            result.as_ref().map(Vec::len)
        );
        assert!(
            result.is_err(),
            "oversized action must fail before expansion"
        );
        assert_eq!(position, (0.25, 0.75));
        assert_eq!(tracker.active_keys, before_keys);
        assert_eq!(tracker.active_buttons, before_buttons);
        assert_eq!(tracker.active_modifiers, before_modifiers);
        assert_eq!(tracker.last_action_at, before_action_at);
    }

    #[test]
    fn action_budget_rejects_click_expansion() {
        assert_action_budget_rejected(AgentAction::Click {
            x: 200.0,
            y: 150.0,
            button: MouseButton::Left,
            count: 2048,
            normalized: false,
        });
    }

    #[test]
    fn action_budget_rejects_drag_expansion() {
        assert_action_budget_rejected(AgentAction::Drag {
            start_x: 100.0,
            start_y: 100.0,
            end_x: 700.0,
            end_y: 500.0,
            button: MouseButton::Left,
            steps: 4094,
            duration_ms: 400,
            normalized: false,
        });
    }

    #[test]
    fn action_budget_rejects_text_expansion() {
        assert_action_budget_rejected(AgentAction::TypeText {
            text: "a".repeat(2049),
            delay_ms: 0,
            paste_mode: false,
        });
    }

    #[test]
    fn action_budget_accepts_maximum_text_and_drag() {
        let mut tracker = InputStateTracker::default();
        let mut position = (0.0, 0.0);
        for action in [
            AgentAction::TypeText {
                text: "A".repeat(2048),
                delay_ms: 0,
                paste_mode: false,
            },
            AgentAction::Drag {
                start_x: 0.0,
                start_y: 0.0,
                end_x: 799.0,
                end_y: 599.0,
                button: MouseButton::Left,
                steps: 4093,
                duration_ms: 400,
                normalized: false,
            },
        ] {
            assert_eq!(
                convert_agent_action_to_events(&action, &mut tracker, &mut position, 800.0, 600.0,)
                    .unwrap()
                    .len(),
                4096
            );
        }
    }

    #[test]
    fn nv12_to_rgb_rejects_odd_and_underflowing_dimensions() {
        // Advertised length passes the old size check but the first pixel read
        // its V component past the end of the buffer.
        assert_eq!(nv12_to_rgb(2, 1, &[16, 16, 128]), None);
        // Odd width has no defined chroma stride in this packed contract.
        assert_eq!(nv12_to_rgb(3, 2, &[16; 9]), None);
        // Real even dimensions still convert: BT.601 with neutral chroma maps
        // Y=16 to RGB 16 on every channel.
        let rgb = nv12_to_rgb(2, 2, &[16, 16, 16, 16, 128, 128]).unwrap();
        assert_eq!(rgb, vec![16; 12]);
    }

    #[test]
    fn encodes_nv12_screenshot_to_valid_png_and_jpeg() {
        let width = 64u32;
        let height = 64u32;
        let nv12_len = (width * height * 3 / 2) as usize;
        let nv12_buf = vec![128u8; nv12_len];

        let png_base64 =
            encode_nv12_screenshot(width, height, &nv12_buf, ScreenshotFormat::Png).unwrap();
        let png_bytes = base64::prelude::BASE64_STANDARD
            .decode(&png_base64)
            .unwrap();
        assert_eq!(&png_bytes[0..4], &[0x89, 0x50, 0x4E, 0x47]);

        let jpeg_base64 =
            encode_nv12_screenshot(width, height, &nv12_buf, ScreenshotFormat::Jpeg).unwrap();
        let jpeg_bytes = base64::prelude::BASE64_STANDARD
            .decode(&jpeg_base64)
            .unwrap();
        assert_eq!(&jpeg_bytes[0..2], &[0xFF, 0xD8]);
    }

    #[test]
    fn right_mouse_drag_emits_right_dragged_event() {
        let mut tracker = InputStateTracker::default();
        let mut current_pos = (0.0, 0.0);

        let drag = AgentAction::Drag {
            start_x: 100.0,
            start_y: 200.0,
            end_x: 300.0,
            end_y: 400.0,
            button: MouseButton::Right,
            steps: 5,
            duration_ms: 200,
            normalized: false,
        };
        let events =
            convert_agent_action_to_events(&drag, &mut tracker, &mut current_pos, 1000.0, 1000.0)
                .unwrap();
        assert!(events.len() >= 7); // MouseMove, MouseDown, 5 drags, MouseUp
        let has_right_dragged = events
            .iter()
            .any(|e| e.event_type == InputEventType::RightMouseDragged);
        assert!(
            has_right_dragged,
            "drag with right button must emit RightMouseDragged events"
        );
        let has_right_down = events
            .iter()
            .any(|e| e.event_type == InputEventType::RightMouseDown);
        assert!(has_right_down);
        let has_right_up = events
            .iter()
            .any(|e| e.event_type == InputEventType::RightMouseUp);
        assert!(has_right_up);
    }

    #[test]
    fn types_multilingual_text_with_unicode_char_events() {
        let mut tracker = InputStateTracker::default();
        let mut current_pos = (0.0, 0.0);

        let type_text = AgentAction::TypeText {
            text: "Hello 세계 🚀".to_string(),
            delay_ms: 0,
            paste_mode: false,
        };
        let events = convert_agent_action_to_events(
            &type_text,
            &mut tracker,
            &mut current_pos,
            1000.0,
            1000.0,
        )
        .unwrap();

        // "Hello" = 10 events (5 chars × 2 for KeyDown/KeyUp)
        // " " (space) = 2 events
        // "세" (Korean) = 1 or more UnicodeChar events
        // "계" (Korean) = 1 or more UnicodeChar events
        // " " (space) = 2 events
        // "🚀" (emoji, multi-code-unit) = 2 UnicodeChar events (surrogate pair)
        let has_unicode_events = events
            .iter()
            .any(|e| e.event_type == InputEventType::UnicodeChar);
        assert!(
            has_unicode_events,
            "TypeText with non-ASCII characters must generate UnicodeChar events"
        );
        // Verify no silent drops: events should include both ASCII and non-ASCII
        let has_ascii_events = events
            .iter()
            .any(|e| e.event_type == InputEventType::KeyDown);
        assert!(
            has_ascii_events,
            "TypeText must synthesize ASCII characters with KeyDown/KeyUp"
        );
    }

    #[test]
    fn left_mouse_drag_emits_left_dragged_event() {
        let mut tracker = InputStateTracker::default();
        let mut current_pos = (0.0, 0.0);

        let drag = AgentAction::Drag {
            start_x: 100.0,
            start_y: 200.0,
            end_x: 300.0,
            end_y: 400.0,
            button: MouseButton::Left,
            steps: 5,
            duration_ms: 200,
            normalized: false,
        };
        let events =
            convert_agent_action_to_events(&drag, &mut tracker, &mut current_pos, 1000.0, 1000.0)
                .unwrap();
        assert!(events.len() >= 7); // MouseMove, MouseDown, 5 drags, MouseUp
        let has_left_dragged = events
            .iter()
            .any(|e| e.event_type == InputEventType::LeftMouseDragged);
        assert!(
            has_left_dragged,
            "drag with left button must emit LeftMouseDragged events"
        );
        let has_left_down = events
            .iter()
            .any(|e| e.event_type == InputEventType::LeftMouseDown);
        assert!(has_left_down);
        let has_left_up = events
            .iter()
            .any(|e| e.event_type == InputEventType::LeftMouseUp);
        assert!(has_left_up);
    }

    #[test]
    fn serializes_screen_info_with_logical_dimensions_and_monitors() {
        let monitor1 = MonitorInfo {
            id: 1,
            name: "HDMI-1".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            is_primary: true,
        };
        let monitor2 = MonitorInfo {
            id: 2,
            name: "DP-1".to_string(),
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
            scale: 2.0,
            is_primary: false,
        };
        let screen = ScreenInfo {
            width: 3840,
            height: 1440,
            scale: 1.5,
            logical_width: Some(2560),
            logical_height: Some(960),
            monitors: vec![monitor1, monitor2],
            connected_host: "test-host".to_string(),
        };
        let json = serde_json::to_value(&screen).unwrap();
        assert_eq!(json["width"], 3840);
        assert_eq!(json["height"], 1440);
        assert_eq!(json["scale"], 1.5);
        assert_eq!(json["logical_width"], 2560);
        assert_eq!(json["logical_height"], 960);
        assert_eq!(json["monitors"].as_array().unwrap().len(), 2);
        assert_eq!(json["monitors"][0]["id"], 1);
        assert_eq!(json["monitors"][0]["name"], "HDMI-1");
        assert_eq!(json["monitors"][0]["is_primary"], true);
        assert_eq!(json["monitors"][1]["scale"], 2.0);
    }

    #[test]
    fn deserializes_screen_info_with_backward_compatibility() {
        // Old JSON without logical_width, logical_height, and monitors
        let old_json = r#"{
            "width": 1920,
            "height": 1080,
            "scale": 1.0,
            "connected_host": "legacy-host"
        }"#;
        let screen: ScreenInfo = serde_json::from_str(old_json).unwrap();
        assert_eq!(screen.width, 1920);
        assert_eq!(screen.height, 1080);
        assert_eq!(screen.scale, 1.0);
        assert_eq!(screen.logical_width, None);
        assert_eq!(screen.logical_height, None);
        assert_eq!(screen.monitors, Vec::new());
        assert_eq!(screen.connected_host, "legacy-host");
    }

    #[test]
    fn deserializes_screen_info_with_new_fields() {
        let new_json = r#"{
            "width": 3840,
            "height": 1440,
            "scale": 2.0,
            "logical_width": 1920,
            "logical_height": 720,
            "monitors": [
                {
                    "id": 1,
                    "name": "HDMI",
                    "x": 0,
                    "y": 0,
                    "width": 1920,
                    "height": 1080,
                    "scale": 1.0,
                    "is_primary": true
                }
            ],
            "connected_host": "new-host"
        }"#;
        let screen: ScreenInfo = serde_json::from_str(new_json).unwrap();
        assert_eq!(screen.width, 3840);
        assert_eq!(screen.logical_width, Some(1920));
        assert_eq!(screen.logical_height, Some(720));
        assert_eq!(screen.monitors.len(), 1);
        assert_eq!(screen.monitors[0].id, 1);
        assert_eq!(screen.monitors[0].name, "HDMI");
        assert!(screen.monitors[0].is_primary);
    }

    #[test]
    fn normalizes_coordinates_from_physical_pixels() {
        // Physical pixel 960, 270 on 1920x1080 display = normalized 0.5, 0.75
        let (x, y) = normalize_agent_coordinates(960.0, 270.0, false, 1920.0, 1080.0).unwrap();
        assert_eq!((x, y), (0.5, 0.75));

        // Left edge: physical 0, 0 = normalized 0.0, 1.0
        let (x, y) = normalize_agent_coordinates(0.0, 0.0, false, 1920.0, 1080.0).unwrap();
        assert_eq!((x, y), (0.0, 1.0));

        // Right edge: physical 1920, 1080 = normalized 1.0, 0.0
        let (x, y) = normalize_agent_coordinates(1920.0, 1080.0, false, 1920.0, 1080.0).unwrap();
        assert_eq!((x, y), (1.0, 0.0));

        // Out of bounds: physical 2400, 1500 clamped to 1.0, 0.0
        let (x, y) = normalize_agent_coordinates(2400.0, 1500.0, false, 1920.0, 1080.0).unwrap();
        assert!((x - 1.0).abs() < 1e-6);
        assert!((y - 0.0).abs() < 1e-6);

        // Negative physical: clamped to 0.0, 1.0
        let (x, y) = normalize_agent_coordinates(-100.0, -100.0, false, 1920.0, 1080.0).unwrap();
        assert_eq!((x, y), (0.0, 1.0));
    }

    #[test]
    fn normalizes_already_normalized_coordinates() {
        // When normalized=true, expects 0.0-1.0 range, applies clamping and Y flip
        let (x, y) = normalize_agent_coordinates(0.5, 0.25, true, 1920.0, 1080.0).unwrap();
        assert_eq!((x, y), (0.5, 0.75));

        let (x, y) = normalize_agent_coordinates(0.0, 0.0, true, 1920.0, 1080.0).unwrap();
        assert_eq!((x, y), (0.0, 1.0));

        let (x, y) = normalize_agent_coordinates(1.0, 1.0, true, 1920.0, 1080.0).unwrap();
        assert_eq!((x, y), (1.0, 0.0));
    }

    #[test]
    fn rejects_non_finite_coordinates() {
        assert!(normalize_agent_coordinates(f32::NAN, 0.0, true, 1920.0, 1080.0).is_err());
        assert!(normalize_agent_coordinates(0.0, f32::NAN, true, 1920.0, 1080.0).is_err());
        assert!(normalize_agent_coordinates(f32::INFINITY, 0.0, false, 1920.0, 1080.0).is_err());
        assert!(
            normalize_agent_coordinates(0.0, f32::NEG_INFINITY, false, 1920.0, 1080.0).is_err()
        );
    }

    #[test]
    fn monitor_info_equality() {
        let m1 = MonitorInfo {
            id: 1,
            name: "HDMI".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            is_primary: true,
        };
        let m2 = MonitorInfo {
            id: 1,
            name: "HDMI".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            is_primary: true,
        };
        let m3 = MonitorInfo {
            id: 2,
            name: "DP".to_string(),
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
            scale: 2.0,
            is_primary: false,
        };
        assert_eq!(m1, m2);
        assert_ne!(m1, m3);
    }

    #[test]
    fn screenshot_options_crop_resize_and_cursor_overlay() {
        let w = 200u32;
        let h = 100u32;
        let nv12 = vec![128u8; (w * h * 3 / 2) as usize];
        let overlay = CursorOverlay {
            cursor: CursorSnapshot {
                x: 0.5,
                y: 0.5,
                visible: true,
                cursor_type: 0,
                shape_id: 0,
            },
            shape: None,
        };
        let encoded = encode_nv12_screenshot_with_options(
            w,
            h,
            &nv12,
            ScreenshotOptions {
                format: ScreenshotFormat::Jpeg,
                quality: Some(80),
                max_edge: Some(60),
                crop: Some(CropRect {
                    x: 0.25,
                    y: 0.25,
                    width: 0.5,
                    height: 0.5,
                    normalized: true,
                }),
                include_cursor: true,
            },
            Some(&overlay),
        )
        .unwrap();
        assert_eq!(encoded.mime_type, "image/jpeg");
        assert_eq!(encoded.source_width, 200);
        assert_eq!(encoded.source_height, 100);
        assert_eq!(encoded.width, 60);
        assert_eq!(encoded.height, 30);
        let crop = encoded.crop_applied.unwrap();
        assert_eq!((crop.x, crop.y, crop.width, crop.height), (50, 25, 100, 50));
        assert!(!encoded.base64.is_empty());
    }

    #[test]
    fn steps_preserve_pacing_unicode_and_paste_mode() {
        let mut tracker = InputStateTracker::default();
        let mut pos = (0.5, 0.5);

        let key_steps = convert_agent_action_to_steps(
            &AgentAction::KeyPress {
                key: "Enter".into(),
                hold_ms: 80,
            },
            &mut tracker,
            &mut pos,
            1920.0,
            1080.0,
            false,
        )
        .unwrap();
        assert!(matches!(key_steps[1], InputStep::Sleep(d) if d == Duration::from_millis(80)));

        let unicode_steps = convert_agent_action_to_steps(
            &AgentAction::TypeText {
                text: "hi 한글!".into(),
                delay_ms: 0,
                paste_mode: false,
            },
            &mut tracker,
            &mut pos,
            1920.0,
            1080.0,
            false,
        )
        .unwrap();
        assert!(unicode_steps
            .iter()
            .any(|s| matches!(s, InputStep::UnicodeText(t) if t == "한글")));

        let paste_steps = convert_agent_action_to_steps(
            &AgentAction::TypeText {
                text: "복사할 텍스트".into(),
                delay_ms: 0,
                paste_mode: true,
            },
            &mut tracker,
            &mut pos,
            1920.0,
            1080.0,
            true,
        )
        .unwrap();
        assert!(matches!(&paste_steps[0], InputStep::ClipboardPaste(t) if t == "복사할 텍스트"));
        assert!(paste_steps.iter().any(|s| matches!(
            s,
            InputStep::Event(ev)
                if ev.event_type == InputEventType::KeyDown && ev.modifiers.contains(Modifiers::COMMAND)
        )));

        // KeyPress and Hotkey preserve modifiers currently held via KeyDown.
        let mut held_tracker = InputStateTracker::default();
        let mut held_pos = (0.5_f32, 0.5_f32);
        let _ = convert_agent_action_to_steps(
            &AgentAction::KeyDown {
                key: "shift".into(),
            },
            &mut held_tracker,
            &mut held_pos,
            1920.0,
            1080.0,
            false,
        )
        .unwrap();
        let press_with_shift = convert_agent_action_to_steps(
            &AgentAction::KeyPress {
                key: "a".into(),
                hold_ms: 0,
            },
            &mut held_tracker,
            &mut held_pos,
            1920.0,
            1080.0,
            false,
        )
        .unwrap();
        assert!(press_with_shift.iter().all(|s| match s {
            InputStep::Event(ev) => ev.modifiers.contains(Modifiers::SHIFT),
            _ => true,
        }));
        let hotkey_with_shift = convert_agent_action_to_events(
            &AgentAction::Hotkey {
                keys: vec!["ctrl".into(), "z".into()],
            },
            &mut held_tracker,
            &mut held_pos,
            1920.0,
            1080.0,
        )
        .unwrap();
        assert!(hotkey_with_shift.iter().all(|ev| {
            ev.modifiers.contains(Modifiers::SHIFT) && ev.modifiers.contains(Modifiers::CONTROL)
        }));
    }

    #[test]
    fn nv12_crop_and_scale_matches_bt709_accuracy_with_odd_crop_and_bad_inputs() {
        let w = 64u32;
        let h = 48u32;
        let y_len = (w * h) as usize;
        let mut nv12 = vec![0u8; y_len + y_len / 2];
        for y in 0..h as usize {
            for x in 0..w as usize {
                nv12[y * w as usize + x] = ((x * 3 + y * 5) % 256) as u8;
            }
        }
        for y in 0..(h as usize / 2) {
            for x in (0..w as usize).step_by(2) {
                let off = y_len + y * w as usize + x;
                nv12[off] = (64 + (x % 128)) as u8;
                nv12[off + 1] = (192 - (y % 128)) as u8;
            }
        }

        // Odd crop origin (1, 3) and odd crop dimensions (17x15) must match full-frame
        // BT.709 f32 reference within 1 LSB.
        let cropped = nv12_crop_scale_to_rgb(
            w,
            h,
            &nv12,
            Some(AppliedCrop {
                x: 1,
                y: 3,
                width: 17,
                height: 15,
            }),
            17,
            15,
        )
        .unwrap();
        assert_eq!(cropped.len(), 17 * 15 * 3);
        for dy in 0..15usize {
            let sy = 3 + dy;
            for dx in 0..17usize {
                let sx = 1 + dx;
                let y_val = nv12[sy * w as usize + sx] as f32;
                let uv_off = y_len + (sy / 2) * w as usize + (sx / 2) * 2;
                let u_val = nv12[uv_off] as f32 - 128.0;
                let v_val = nv12[uv_off + 1] as f32 - 128.0;
                let ref_r = (y_val + 1.5748 * v_val).clamp(0.0, 255.0) as i32;
                let ref_g = (y_val - 0.1873 * u_val - 0.4681 * v_val).clamp(0.0, 255.0) as i32;
                let ref_b = (y_val + 1.8556 * u_val).clamp(0.0, 255.0) as i32;
                let dst = (dy * 17 + dx) * 3;
                assert!((i32::from(cropped[dst]) - ref_r).abs() <= 1);
                assert!((i32::from(cropped[dst + 1]) - ref_g).abs() <= 1);
                assert!((i32::from(cropped[dst + 2]) - ref_b).abs() <= 1);
            }
        }

        // Bad-condition inputs must fail cleanly without panicking.
        let basic_crop = Some(AppliedCrop {
            x: 0,
            y: 0,
            width: 16,
            height: 16,
        });
        assert!(nv12_crop_scale_to_rgb(63, 48, &nv12, basic_crop.clone(), 16, 16).is_none());
        assert!(nv12_crop_scale_to_rgb(64, 47, &nv12, basic_crop.clone(), 16, 16).is_none());
        assert!(
            nv12_crop_scale_to_rgb(64, 48, &nv12[..y_len], basic_crop.clone(), 16, 16).is_none()
        );
        assert!(nv12_crop_scale_to_rgb(64, 48, &nv12, basic_crop.clone(), 0, 16).is_none());
        assert!(nv12_crop_scale_to_rgb(64, 48, &nv12, basic_crop, 16, 0).is_none());

        // Zero-dimension cursor shape must not panic during overlay compositing.
        let zero_shape_overlay = CursorOverlay {
            cursor: CursorSnapshot {
                x: 0.5,
                y: 0.5,
                visible: true,
                cursor_type: 1,
                shape_id: 1,
            },
            shape: Some(ferryx_rd_proto::CursorShape {
                shape_id: 1,
                width: 0,
                height: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba: Vec::new(),
            }),
        };
        let encoded = encode_nv12_screenshot_with_options(
            w,
            h,
            &nv12,
            ScreenshotOptions {
                format: ScreenshotFormat::Jpeg,
                quality: Some(75),
                max_edge: Some(32),
                crop: Some(CropRect {
                    x: 1.0,
                    y: 3.0,
                    width: 31.0,
                    height: 23.0,
                    normalized: false,
                }),
                include_cursor: true,
            },
            Some(&zero_shape_overlay),
        )
        .unwrap();
        assert_eq!((encoded.width, encoded.height), (31, 23));
    }

    #[test]
    fn nv12_crop_scale_matches_full_bt709_crop_and_clamps_bounds() {
        let (w, h) = (32u32, 24u32);
        let mut nv12 = vec![0u8; (w * h * 3 / 2) as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                nv12[y * w as usize + x] = ((x * 7 + y * 5) & 0xFF) as u8;
            }
        }
        let uv_start = (w * h) as usize;
        for y in 0..(h as usize / 2) {
            for x in 0..(w as usize / 2) {
                nv12[uv_start + y * w as usize + x * 2] = (96 + x * 4) as u8;
                nv12[uv_start + y * w as usize + x * 2 + 1] = (140 - y * 3) as u8;
            }
        }
        let full = nv12_to_rgb(w, h, &nv12).unwrap();
        let crop = AppliedCrop {
            x: 5,
            y: 3,
            width: 11,
            height: 9,
        };
        let cropped = nv12_crop_scale_to_rgb(w, h, &nv12, Some(crop), 11, 9).unwrap();
        for dy in 0..9usize {
            for dx in 0..11usize {
                let src_i = ((3 + dy) * w as usize + (5 + dx)) * 3;
                let dst_i = (dy * 11 + dx) * 3;
                assert_eq!(&cropped[dst_i..dst_i + 3], &full[src_i..src_i + 3]);
            }
        }
        // Oversized crop clamps cleanly inside source dimensions.
        let clamped = nv12_crop_scale_to_rgb(
            w,
            h,
            &nv12,
            Some(AppliedCrop {
                x: 28,
                y: 20,
                width: 100,
                height: 100,
            }),
            4,
            4,
        )
        .unwrap();
        assert_eq!(clamped.len(), 4 * 4 * 3);
    }

    #[test]
    fn fast_png_screenshot_crop_and_downscale_decode_cleanly() {
        let (w, h) = (64u32, 48u32);
        let mut nv12 = vec![128u8; (w * h * 3 / 2) as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                nv12[y * w as usize + x] = ((x * 3 + y * 4) & 0xFF) as u8;
            }
        }
        let cropped = encode_nv12_screenshot_with_options(
            w,
            h,
            &nv12,
            ScreenshotOptions {
                format: ScreenshotFormat::Png,
                quality: None,
                max_edge: None,
                crop: Some(CropRect {
                    x: 10.0,
                    y: 8.0,
                    width: 24.0,
                    height: 18.0,
                    normalized: false,
                }),
                include_cursor: false,
            },
            None,
        )
        .unwrap();
        assert_eq!((cropped.width, cropped.height), (24, 18));
        let raw_png = base64::prelude::BASE64_STANDARD
            .decode(&cropped.base64)
            .unwrap();
        let decoded = image::load_from_memory_with_format(&raw_png, image::ImageFormat::Png)
            .expect("valid PNG output");
        assert_eq!((decoded.width(), decoded.height()), (24, 18));

        let scaled = encode_nv12_screenshot_with_options(
            w,
            h,
            &nv12,
            ScreenshotOptions {
                format: ScreenshotFormat::Png,
                quality: None,
                max_edge: Some(32),
                crop: None,
                include_cursor: false,
            },
            None,
        )
        .unwrap();
        assert_eq!((scaled.width, scaled.height), (32, 24));
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_agent_screenshot_crop_and_resize_4k() {
        use std::hint::black_box;
        let w = 3840u32;
        let h = 2160u32;
        let nv12 = vec![128u8; (w as usize) * (h as usize) * 3 / 2];
        let crop = Some(AppliedCrop {
            x: 100,
            y: 100,
            width: 256,
            height: 256,
        });

        let iters = 20u32;
        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            let rgb = nv12_crop_scale_to_rgb(w, h, &nv12, crop.clone(), 256, 256).unwrap();
            black_box(rgb);
        }
        let crop_ms = t0.elapsed().as_secs_f64() * 1e3 / f64::from(iters);

        let t1 = std::time::Instant::now();
        for _ in 0..iters {
            let rgb = nv12_crop_scale_to_rgb(w, h, &nv12, None, 1280, 720).unwrap();
            black_box(rgb);
        }
        let resize_ms = t1.elapsed().as_secs_f64() * 1e3 / f64::from(iters);

        println!(
            "10WH_BENCH agent_screenshot_4k_crop256_ms={crop_ms:.3} agent_screenshot_4k_resize1280_ms={resize_ms:.3}"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_screenshot_crop_and_fast_png_4k() {
        let (w, h) = (3840u32, 2160u32);
        let mut nv12 = vec![128u8; (w as usize * h as usize * 3) / 2];
        for (i, b) in nv12[..w as usize * h as usize].iter_mut().enumerate() {
            *b = (i.wrapping_mul(31) >> 8) as u8;
        }
        let t0 = std::time::Instant::now();
        let crop_res = encode_nv12_screenshot_with_options(
            w,
            h,
            &nv12,
            ScreenshotOptions {
                format: ScreenshotFormat::Png,
                quality: None,
                max_edge: None,
                crop: Some(CropRect {
                    x: 100.0,
                    y: 100.0,
                    width: 256.0,
                    height: 256.0,
                    normalized: false,
                }),
                include_cursor: false,
            },
            None,
        )
        .unwrap();
        let crop_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = std::time::Instant::now();
        let full_res = encode_nv12_screenshot_with_options(
            w,
            h,
            &nv12,
            ScreenshotOptions {
                format: ScreenshotFormat::Png,
                quality: None,
                max_edge: Some(1280),
                crop: None,
                include_cursor: false,
            },
            None,
        )
        .unwrap();
        let full_ms = t1.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH agent_screenshot_4k crop256_ms={crop_ms:.2} crop256_bytes={} downscale1280_ms={full_ms:.2} downscale1280_bytes={}",
            crop_res.bytes, full_res.bytes
        );
    }
}
