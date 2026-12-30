//! CoreText and CoreGraphics based color emoji rasterizer (macOS only).

#[cfg(target_os = "macos")]
pub mod macos {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};

    use objc2_core_foundation::{
        kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFAttributedString,
        CFDictionary, CFRetained, CFString, CGFloat,
    };
    use objc2_core_graphics::CGColorSpace;
    use objc2_core_text::{kCTFontAttributeName, CTFont, CTLine};

    #[repr(C)]
    pub struct CGContext {
        _private: [u8; 0],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RasterRect {
        x: CGFloat,
        y: CGFloat,
        width: CGFloat,
        height: CGFloat,
    }

    extern "C" {
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *const CGColorSpace,
            bitmap_info: u32,
        ) -> *mut CGContext;

        fn CGContextClearRect(context: *mut CGContext, rect: RasterRect);
        fn CGContextRelease(context: *mut CGContext);
        fn CGContextSetTextPosition(context: *mut CGContext, x: CGFloat, y: CGFloat);
        fn CTLineDraw(line: &CTLine, context: *mut CGContext);
    }

    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CG_BITMAP_BYTE_ORDER_32_BIG: u32 = 4 << 12; // 0x4000
    const BITMAP_INFO_RGBA: u32 =
        K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST | K_CG_BITMAP_BYTE_ORDER_32_BIG;
    const EMOJI_FONT_CACHE_MAX_ENTRIES: usize = 32;

    struct SendColorSpace(CFRetained<CGColorSpace>);
    // SAFETY: CGColorSpace is immutable and thread-safe in CoreGraphics.
    unsafe impl Send for SendColorSpace {}
    unsafe impl Sync for SendColorSpace {}

    fn cached_rgb_color_space() -> Option<&'static CGColorSpace> {
        static COLOR_SPACE: OnceLock<Option<SendColorSpace>> = OnceLock::new();
        COLOR_SPACE
            .get_or_init(|| CGColorSpace::new_device_rgb().map(SendColorSpace))
            .as_ref()
            .map(|cs| &*cs.0)
    }

    struct SendEmojiFont(CFRetained<CTFont>);
    // SAFETY: CTFont is immutable and thread-safe once constructed.
    unsafe impl Send for SendEmojiFont {}

    fn cached_emoji_font(size: f64) -> CFRetained<CTFont> {
        static FONTS: OnceLock<Mutex<HashMap<u32, SendEmojiFont>>> = OnceLock::new();
        let cache = FONTS.get_or_init(|| Mutex::new(HashMap::new()));
        let key = (size * 10.0).round().clamp(1.0, u32::MAX as f64) as u32;
        let mut guard = match cache.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(entry) = guard.get(&key) {
            return entry.0.clone();
        }
        let font_name = CFString::from_str("Apple Color Emoji");
        let font = unsafe { CTFont::with_name(&font_name, size, ptr::null()) };
        if guard.len() >= EMOJI_FONT_CACHE_MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(key, SendEmojiFont(font.clone()));
        font
    }

    struct ScratchColorBitmapContext {
        context: *mut CGContext,
        buffer: Box<[u8]>,
        width: u32,
        height: u32,
    }

    // SAFETY: Accessed exclusively through `SCRATCH_COLOR_CONTEXT`.
    unsafe impl Send for ScratchColorBitmapContext {}

    impl Drop for ScratchColorBitmapContext {
        fn drop(&mut self) {
            if !self.context.is_null() {
                unsafe { CGContextRelease(self.context) };
                self.context = ptr::null_mut();
            }
        }
    }

    impl ScratchColorBitmapContext {
        fn new(width: u32, height: u32) -> Option<Self> {
            let color_space = cached_rgb_color_space()?;
            let bytes_per_row = (width as usize).checked_mul(4)?;
            let total_bytes = bytes_per_row.checked_mul(height as usize)?;
            let mut buffer = vec![0u8; total_bytes].into_boxed_slice();
            let context = unsafe {
                CGBitmapContextCreate(
                    buffer.as_mut_ptr() as *mut c_void,
                    width as usize,
                    height as usize,
                    8,
                    bytes_per_row,
                    color_space as *const CGColorSpace,
                    BITMAP_INFO_RGBA,
                )
            };
            if context.is_null() {
                return None;
            }
            Some(Self {
                context,
                buffer,
                width,
                height,
            })
        }

        fn clear(&mut self) {
            unsafe {
                CGContextClearRect(
                    self.context,
                    RasterRect {
                        x: 0.0,
                        y: 0.0,
                        width: self.width as CGFloat,
                        height: self.height as CGFloat,
                    },
                );
            }
        }
    }

    static SCRATCH_COLOR_CONTEXT: Mutex<Option<ScratchColorBitmapContext>> = Mutex::new(None);

    static LOGGED_ERROR: AtomicBool = AtomicBool::new(false);

    fn log_error_once(msg: &str) {
        if !LOGGED_ERROR.swap(true, Ordering::Relaxed) {
            tracing::warn!("Color glyph rasterization error: {msg}");
        }
    }

    /// Rasterizes a text cluster into an RGBA8 premultiplied pixel buffer (width * height * 4),
    /// row-major, top-left origin.
    pub fn rasterize_color_glyph(
        text: &str,
        width: u32,
        height: u32,
        font_size: f32,
    ) -> Option<Vec<u8>> {
        if text.is_empty() || width == 0 || height == 0 || font_size <= 0.0 {
            return None;
        }

        let result = std::panic::catch_unwind(|| {
            let cf_str = CFString::from_str(text);
            let mut font = cached_emoji_font(font_size as f64);

            let create_line = |font_ref: &CFRetained<CTFont>| -> Option<(CFRetained<CTLine>, CGFloat, CGFloat, CGFloat)> {
                let font_attr_ptr = unsafe { kCTFontAttributeName as *const CFString as *const c_void };
                let mut keys = [font_attr_ptr];
                let mut values = [CFRetained::as_ptr(font_ref).as_ptr() as *const c_void];
                let attributes = unsafe {
                    CFDictionary::new(
                        None,
                        keys.as_mut_ptr(),
                        values.as_mut_ptr(),
                        1,
                        &kCFTypeDictionaryKeyCallBacks,
                        &kCFTypeDictionaryValueCallBacks,
                    )?
                };

                let attr_str = unsafe {
                    CFAttributedString::new(
                        None,
                        Some(&cf_str),
                        Some(&attributes),
                    )?
                };

                let line = unsafe { CTLine::with_attributed_string(&attr_str) };
                let mut ascent: CGFloat = 0.0;
                let mut descent: CGFloat = 0.0;
                let mut leading: CGFloat = 0.0;
                let typographic_width = unsafe {
                    line.typographic_bounds(&mut ascent, &mut descent, &mut leading)
                };

                Some((line, typographic_width, ascent, descent))
            };

            let (mut line, mut typographic_width, mut ascent, mut descent) = create_line(&font)?;

            if typographic_width <= 0.0 && ascent <= 0.0 {
                return None;
            }

            let init_font_height = ascent + descent;
            let scale_ratio_y = if init_font_height > (height as f64 + 1.0) && height > 0 {
                (height as f64) / init_font_height
            } else {
                1.0
            };
            let scale_ratio_x = if typographic_width > (width as f64 + 1.0) && width > 0 {
                (width as f64) / typographic_width
            } else {
                1.0
            };
            let scale_ratio = scale_ratio_x.min(scale_ratio_y);

            if scale_ratio < 0.99 {
                let scaled_size = (font_size as f64) * scale_ratio;
                font = cached_emoji_font(scaled_size);
                if let Some((l, tw, a, d)) = create_line(&font) {
                    line = l;
                    typographic_width = tw;
                    ascent = a;
                    descent = d;
                }
            }

            let font_height = ascent + descent;
            let v_offset = (((height as f64) - font_height) / 2.0).floor();
            // CoreGraphics coordinates: (0,0) is bottom-left. Baseline Y is distance from bottom.
            let baseline_cg_y = (descent + v_offset.max(0.0)).round();

            // Horizontal alignment: center glyph horizontally within target width if smaller
            let pos_x = if typographic_width > 0.0 && typographic_width < (width as f64) {
                (((width as f64) - typographic_width) / 2.0).floor()
            } else {
                0.0
            };

            let mut guard = match SCRATCH_COLOR_CONTEXT.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let needs_recreate = guard
                .as_ref()
                .is_none_or(|ctx| ctx.width != width || ctx.height != height);
            if needs_recreate {
                *guard = ScratchColorBitmapContext::new(width, height);
            }
            let scratch = guard.as_mut()?;
            scratch.clear();

            unsafe {
                CGContextSetTextPosition(scratch.context, pos_x, baseline_cg_y);
                CTLineDraw(&line, scratch.context);
            }

            // Check if any pixels were actually drawn
            let has_non_zero_pixel = scratch.buffer.iter().any(|&b| b != 0);
            if !has_non_zero_pixel {
                return None;
            }

            let out = scratch.buffer.to_vec();
            Some(out)
        });

        match result {
            Ok(opt) => opt,
            Err(_) => {
                log_error_once("panic during color glyph rasterization");
                None
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub mod non_macos {
    pub fn rasterize_color_glyph(
        _text: &str,
        _width: u32,
        _height: u32,
        _font_size: f32,
    ) -> Option<Vec<u8>> {
        None
    }
}

#[cfg(target_os = "macos")]
pub use macos::rasterize_color_glyph;

#[cfg(not(target_os = "macos"))]
pub use non_macos::rasterize_color_glyph;

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use super::*;

    #[test]
    #[cfg(target_os = "macos")]
    fn test_rasterize_color_glyph_cat_emoji() {
        let width = 32;
        let height = 32;
        let font_size = 16.0;
        let result = rasterize_color_glyph("😺", width, height, font_size);
        assert!(
            result.is_some(),
            "rasterize_color_glyph(\"😺\") must return Some"
        );

        let buffer = result.unwrap();
        assert_eq!(buffer.len(), (width * height * 4) as usize);

        // Find at least one pixel where alpha > 200 and NOT all channels equal (proves color, not silhouette)
        let mut found_color_pixel = false;
        for chunk in buffer.as_chunks::<4>().0 {
            let r = chunk[0];
            let g = chunk[1];
            let b = chunk[2];
            let a = chunk[3];
            if a > 200 && !(r == g && g == b) {
                found_color_pixel = true;
                break;
            }
        }

        assert!(
            found_color_pixel,
            "must have at least one pixel with alpha > 200 and distinct RGB channels (color emoji)"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_rasterize_color_glyph_complex_sequences() {
        for emoji in ["👨‍👩‍👧‍👦", "🇺🇸", "⚡\u{fe0f}", "❤️"] {
            let result = rasterize_color_glyph(emoji, 32, 32, 16.0);
            assert!(result.is_some(), "emoji {emoji:?} must rasterize");
            let buf = result.unwrap();
            assert!(
                buf.iter().any(|&b| b > 0),
                "emoji {emoji:?} must have non-zero pixels"
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_rasterize_color_glyph_orientation() {
        let width = 32;
        let height = 32;
        let font_size = 16.0;

        // Extracts white arrow symbol pixel counts per row inside the emoji button
        let arrow_pixels_per_row = |buf: &[u8]| -> Vec<usize> {
            (0..height)
                .map(|y| {
                    (0..width)
                        .filter(|&x| {
                            let idx = ((y * width + x) * 4) as usize;
                            let r = buf[idx];
                            let g = buf[idx + 1];
                            let b = buf[idx + 2];
                            let a = buf[idx + 3];
                            a > 128 && r > 180 && g > 180 && b > 180
                        })
                        .count()
                })
                .collect()
        };

        // Up arrow '⬆️' (U+2B06 U+FE0F): arrowhead is in upper half (rows 12..17), shaft in lower half (rows 18..24)
        let up_arrow = rasterize_color_glyph("⬆\u{fe0f}", width, height, font_size)
            .expect("must rasterize up arrow");
        let up_rows = arrow_pixels_per_row(&up_arrow);
        let up_upper_head: usize = up_rows[12..=17].iter().sum();
        let up_lower_shaft: usize = up_rows[18..=24].iter().sum();
        assert!(
            up_upper_head > up_lower_shaft,
            "Up arrow '⬆️' must have more pixels in upper arrowhead ({up_upper_head}) than lower shaft ({up_lower_shaft})"
        );

        // Down arrow '⬇️' (U+2B07 U+FE0F): shaft in upper half (rows 11..17), arrowhead in lower half (rows 18..23)
        let down_arrow = rasterize_color_glyph("⬇\u{fe0f}", width, height, font_size)
            .expect("must rasterize down arrow");
        let down_rows = arrow_pixels_per_row(&down_arrow);
        let down_upper_shaft: usize = down_rows[11..=17].iter().sum();
        let down_lower_head: usize = down_rows[18..=23].iter().sum();
        assert!(
            down_lower_head > down_upper_shaft,
            "Down arrow '⬇️' must have more pixels in lower arrowhead ({down_lower_head}) than upper shaft ({down_upper_shaft})"
        );
    }
}
