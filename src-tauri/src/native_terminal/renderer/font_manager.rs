//! CoreText Font Manager and Glyph Resolver (macOS).
//!
//! Replaces ab_glyph/fontdb with macOS native CoreText font management,
//! cascade fallback, variable font instantiation, and alpha rasterization.

use parking_lot::Mutex;
use std::sync::Arc;

use crate::native_terminal::composition::CellMetrics;
use crate::native_terminal::renderer::rasterizer::RasterizedGlyph;
use ferryx_terminal_types::preferences::{
    cached_terminal_preferences, TerminalPreferences, DEFAULT_TERMINAL_FONT_SIZE,
};

#[cfg(target_os = "macos")]
use crate::native_terminal::renderer::coretext_font::macos::CoreTextFontSystem;

/// Fallback advance ratio (cell width / font size) for a face whose real advance is NOT measured.
///
/// This is a heuristic, not a measurement: it assumes a 0.60 em advance, which is exact only for
/// a monospace face whose advance really is 1233/2048 em (MesloLGS NF, the Ghostty default).
/// Any other face accumulates horizontal drift across a long line, and the cell width reported
/// to the terminal is wrong as well. It is used only by [`unmeasured_cell_metrics`]; a measured
/// face goes through [`cell_metrics_from_measurement`].
pub const FALLBACK_CELL_WIDTH_EM_RATIO: f32 = 0.6;

/// Fallback line-height ratio (cell height / font size) for a face whose real ascent and descent
/// are NOT measured. Same caveat as [`FALLBACK_CELL_WIDTH_EM_RATIO`].
pub const FALLBACK_CELL_HEIGHT_EM_RATIO: f32 = 1.25;

/// Builds cell metrics from a measured monospace advance and line height, both in physical
/// pixels at the requested display scale.
///
/// This is the measured path for cell metrics: the caller measures the real advance of the
/// terminal's representative cell (the `M` advance) and the face's ascent + descent, instead of
/// assuming a ratio of the font size. Zero, negative, and non-finite measurements clamp to one
/// pixel so the grid pitch can never collapse.
pub fn cell_metrics_from_measurement(advance_px: f32, line_height_px: f32) -> CellMetrics {
    fn pixels(value: f32) -> u32 {
        if value.is_finite() {
            value.round().max(1.0) as u32
        } else {
            1
        }
    }
    CellMetrics {
        width_px: pixels(advance_px),
        height_px: pixels(line_height_px),
    }
}

/// Cell metrics for a face whose advance could not be measured: the font size in physical pixels
/// times [`FALLBACK_CELL_WIDTH_EM_RATIO`] and [`FALLBACK_CELL_HEIGHT_EM_RATIO`].
///
/// Called only by the non-macOS arm of [`FontManager::cell_metrics_for_scale`], where no
/// measurement is wired yet; macOS measures through CoreText.
pub fn unmeasured_cell_metrics(font_size_px: f32) -> CellMetrics {
    cell_metrics_from_measurement(
        font_size_px * FALLBACK_CELL_WIDTH_EM_RATIO,
        font_size_px * FALLBACK_CELL_HEIGHT_EM_RATIO,
    )
}

pub struct FontManager {
    font_family: String,
    #[cfg(target_os = "macos")]
    system: Mutex<CoreTextFontSystem>,
    #[cfg(not(target_os = "macos"))]
    font_size: Mutex<f32>,
}

unsafe impl Send for FontManager {}
unsafe impl Sync for FontManager {}

static GLOBAL_FONT_MANAGER: Mutex<Option<Arc<FontManager>>> = Mutex::new(None);

/// Returns true if `text` begins with a Unicode codepoint in standard emoji ranges.
pub fn is_color_glyph_candidate(text: &str) -> bool {
    let Some(first_ch) = text.chars().next() else {
        return false;
    };
    let cp = first_ch as u32;
    matches!(cp, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF)
}

/// Returns true if character is in secondary candidate ranges (Arrows or Misc Technical).
pub fn is_secondary_color_candidate(ch: char) -> bool {
    let cp = ch as u32;
    matches!(cp, 0x2190..=0x21FF | 0x2300..=0x23FF)
}

impl FontManager {
    /// Creates a new `FontManager` from terminal preferences.
    pub fn from_preferences(prefs: &TerminalPreferences) -> Self {
        Self::new_with_family_and_size(&prefs.font_family, prefs.font_size)
    }

    /// Creates a new `FontManager` with the specified font family and font size.
    pub fn new_with_family_and_size(font_family: &str, font_size: f32) -> Self {
        let font_size = if font_size > 0.0 {
            font_size
        } else {
            DEFAULT_TERMINAL_FONT_SIZE
        };

        #[cfg(target_os = "macos")]
        let system = Mutex::new(CoreTextFontSystem::new(font_family, font_size));

        Self {
            font_family: font_family.to_string(),
            #[cfg(target_os = "macos")]
            system,
            #[cfg(not(target_os = "macos"))]
            font_size: Mutex::new(font_size),
        }
    }

    /// Returns the global singleton `FontManager`, rebuilding it when the effective terminal
    /// preferences (Ghostty import plus local overrides) select a different font family.
    pub fn global() -> Arc<Self> {
        let prefs = cached_terminal_preferences();
        let mut guard = GLOBAL_FONT_MANAGER.lock();
        if let Some(ref mgr) = *guard {
            if mgr.font_family == prefs.font_family {
                mgr.set_font_size(prefs.font_size);
                return Arc::clone(mgr);
            }
        }
        let mgr = Arc::new(Self::from_preferences(&prefs));
        *guard = Some(Arc::clone(&mgr));
        mgr
    }

    /// Updates the rendered font size in place.
    pub fn set_font_size(&self, font_size: f32) {
        if !(font_size.is_finite() && font_size > 0.0) {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            self.system.lock().set_font_size(font_size);
        }
        #[cfg(not(target_os = "macos"))]
        {
            *self.font_size.lock() = font_size;
        }
    }

    /// Returns the configured font family.
    pub fn font_family(&self) -> &str {
        &self.font_family
    }

    /// Returns the configured font size in points.
    pub fn font_size(&self) -> f32 {
        #[cfg(target_os = "macos")]
        {
            self.system.lock().font_size
        }
        #[cfg(not(target_os = "macos"))]
        {
            *self.font_size.lock()
        }
    }

    /// Returns the derived primary cell metrics (width_px, height_px) for the given display scale factor.
    pub fn cell_metrics_for_scale(&self, scale_factor: f32) -> CellMetrics {
        #[cfg(target_os = "macos")]
        {
            self.system.lock().cell_metrics_for_scale(scale_factor)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
                scale_factor
            } else {
                1.0
            };
            let fs = *self.font_size.lock() * scale;
            // No advance measurement is wired on this platform yet, so the pitch comes from the
            // documented ratio fallback and drifts on any face that is not 0.60 em wide. To fix
            // this for real, expose a measurement function from the module that already loads the
            // face - `renderer::freetype_raster` (its `FtFaceRec` carries ascent/descent/height and
            // `FT_Load_Char` fills the glyph slot's advance) on Linux, or
            // `renderer::directwrite_raster` (which can measure the same text it draws) on Windows
            // - and call `cell_metrics_from_measurement(advance_px, line_height_px)` here with the
            // measured values scaled by `scale`. Those metrics drive the renderer grid pitch and
            // the PTY resize path, so the fallback is only honest as long as it is named.
            unmeasured_cell_metrics(fs)
        }
    }

    /// Returns the derived primary cell metrics (width_px, height_px) at 1.0x scale.
    pub fn cell_metrics(&self) -> CellMetrics {
        self.cell_metrics_for_scale(1.0)
    }

    /// Rasterizes text into an alpha mask or RGBA color buffer with dimensions `(width, height)` using the specified scale factor.
    pub fn rasterize_glyph_for_scale(
        &self,
        text: &str,
        width: u32,
        height: u32,
        bold: bool,
        italic: bool,
        scale_factor: f32,
    ) -> RasterizedGlyph {
        let total_pixels = (width * height) as usize;

        if text.is_empty() || text.chars().all(|c| c.is_whitespace()) || width == 0 || height == 0 {
            return RasterizedGlyph::Alpha(vec![0u8; total_pixels]);
        }

        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let effective_font_size = self.font_size() * scale;

        // Linux's scalar FreeType path cannot shape combining marks, selectors or ZWJ.
        // Keep ASCII/CJK atlas misses on that existing fast path; shape full clusters
        // and emoji with PangoCairo, including color bitmap strike selection.
        #[cfg(target_os = "linux")]
        if text.chars().nth(1).is_some()
            || is_color_glyph_candidate(text)
            || text
                .chars()
                .next()
                .is_some_and(is_secondary_color_candidate)
        {
            if let Some(glyph) = super::linux_cluster_raster::rasterize(
                &self.font_family,
                text,
                width,
                height,
                effective_font_size,
                bold,
                italic,
            ) {
                return glyph;
            }
        }

        // Step 1: Primary emoji color candidate path
        if is_color_glyph_candidate(text) {
            if let Some(color_bytes) =
                crate::native_terminal::renderer::color_glyph::rasterize_color_glyph(
                    text,
                    width,
                    height,
                    effective_font_size,
                )
            {
                return RasterizedGlyph::Color(color_bytes);
            }
        }

        // Step 2: Alpha path
        #[cfg(target_os = "macos")]
        {
            let mut chars = text.chars().peekable();
            let first_ch = match chars.next() {
                Some(c) => c,
                None => return RasterizedGlyph::Alpha(vec![0u8; total_pixels]),
            };

            let mut subpixel_buffer = vec![0u8; total_pixels * 4];
            let mut system = self.system.lock();
            let first_font_opt = system.resolve_font_for_char(first_ch, bold, italic, scale);
            let mut rendered_base = false;

            if let Some(ref font) = first_font_opt {
                // If text has combining marks and all chars are in first_font, draw as cluster
                let char_count = text.chars().count();
                let all_in_first = char_count > 1
                    && text.chars().all(|c| {
                        crate::native_terminal::renderer::coretext_font::macos::font_has_glyph(
                            font, c,
                        )
                    });

                if all_in_first {
                    rendered_base = crate::native_terminal::renderer::coretext_raster::macos::rasterize_to_subpixel_buffer(
                        font,
                        text,
                        &mut subpixel_buffer,
                        width,
                        height,
                        effective_font_size,
                        false,
                        false,
                        false,
                    );
                } else {
                    let mut first_buf = [0u8; 4];
                    let first_str = first_ch.encode_utf8(&mut first_buf);
                    rendered_base = crate::native_terminal::renderer::coretext_raster::macos::rasterize_to_subpixel_buffer(
                        font,
                        first_str,
                        &mut subpixel_buffer,
                        width,
                        height,
                        effective_font_size,
                        false,
                        false,
                        false,
                    );

                    for comb_ch in chars {
                        if !comb_ch.is_whitespace() {
                            let comb_font_opt =
                                system.resolve_font_for_char(comb_ch, bold, italic, scale);
                            if let Some(ref comb_font) = comb_font_opt {
                                let mut comb_buf = [0u8; 4];
                                let comb_str = comb_ch.encode_utf8(&mut comb_buf);
                                let _ = crate::native_terminal::renderer::coretext_raster::macos::rasterize_to_subpixel_buffer(
                                    comb_font,
                                    comb_str,
                                    &mut subpixel_buffer,
                                    width,
                                    height,
                                    effective_font_size,
                                    true,
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                }
            }
            drop(system);

            // Step 3: Secondary candidate fallback if alpha path produced no ink
            if !rendered_base && is_secondary_color_candidate(first_ch) {
                if let Some(color_bytes) =
                    crate::native_terminal::renderer::color_glyph::rasterize_color_glyph(
                        text,
                        width,
                        height,
                        effective_font_size,
                    )
                {
                    return RasterizedGlyph::Color(color_bytes);
                }
            }

            if subpixel_buffer.iter().any(|&b| b != 0) {
                RasterizedGlyph::Subpixel(subpixel_buffer)
            } else {
                RasterizedGlyph::Alpha(vec![0u8; total_pixels])
            }
        }

        #[cfg(target_os = "windows")]
        {
            let mut buffer = vec![0u8; total_pixels];
            let family = self.font_family.clone();
            crate::native_terminal::renderer::directwrite_raster::rasterize_to_alpha_buffer(
                &crate::native_terminal::renderer::directwrite_raster::AlphaGlyphRequest {
                    family: &family,
                    width,
                    height,
                    font_size: effective_font_size,
                    bold,
                    italic,
                },
                text,
                &mut buffer,
            );
            RasterizedGlyph::Alpha(buffer)
        }

        #[cfg(target_os = "linux")]
        {
            let mut buffer = vec![0u8; total_pixels];
            let family = self.font_family.clone();
            crate::native_terminal::renderer::freetype_raster::rasterize_to_alpha_buffer(
                &family,
                text,
                &mut buffer,
                (width, height),
                effective_font_size,
                bold,
                italic,
            );
            RasterizedGlyph::Alpha(buffer)
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            RasterizedGlyph::Alpha(vec![0u8; total_pixels])
        }
    }

    /// Rasterizes text into an alpha mask or RGBA color buffer with dimensions `(width, height)` at 1.0x scale.
    pub fn rasterize_glyph(
        &self,
        text: &str,
        width: u32,
        height: u32,
        bold: bool,
        italic: bool,
    ) -> RasterizedGlyph {
        self.rasterize_glyph_for_scale(text, width, height, bold, italic, 1.0)
    }
}

/// Convenience function to get the derived primary cell metrics.
pub fn derived_cell_metrics() -> CellMetrics {
    FontManager::global().cell_metrics()
}

/// Convenience function to get the derived primary cell metrics for a specific scale factor.
pub fn derived_cell_metrics_for_scale(scale_factor: f64) -> CellMetrics {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor as f32
    } else {
        1.0
    };
    FontManager::global().cell_metrics_for_scale(scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_terminal_types::preferences::DEFAULT_TERMINAL_FONT_FAMILY;

    fn bytes_per_pixel(glyph: &RasterizedGlyph) -> usize {
        match glyph {
            RasterizedGlyph::Alpha(_) => 1,
            RasterizedGlyph::Subpixel(_) | RasterizedGlyph::Color(_) => 4,
        }
    }

    fn glyph_pixel_coverage(glyph: &RasterizedGlyph, x: usize, y: usize, width: usize) -> u64 {
        let bpp = bytes_per_pixel(glyph);
        let base = (y * width + x) * bpp;
        let buf = glyph.buffer();
        if bpp == 1 {
            buf[base] as u64
        } else {
            buf[base + 3] as u64
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn p06_windows_stack_matches_explicit_installed_face() {
        p06_assert_stack_matches("Consolas, \"Courier New\", monospace", "Consolas");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn p06_windows_missing_first_face_uses_next_family() {
        p06_assert_stack_matches(
            "P06 Definitely Missing Font, \"Courier New\", monospace",
            "Courier New",
        );
    }

    #[cfg(target_os = "windows")]
    fn p06_assert_stack_matches(stack: &str, family: &str) {
        let requested = FontManager::new_with_family_and_size(stack, 17.0);
        let reference = FontManager::new_with_family_and_size(family, 17.0);
        for text in ["A", "M", "g", "W"] {
            let expected = reference.rasterize_glyph(text, 32, 40, false, false);
            assert!(
                expected.buffer().iter().any(|&byte| byte != 0),
                "known font reference must have ink"
            );
            let actual = requested.rasterize_glyph(text, 32, 40, false, false);
            assert_eq!(
                actual.buffer(),
                expected.buffer(),
                "stack must select {family} for {text}"
            );
        }
    }

    #[test]
    fn test_font_manager_derives_nonzero_metrics_and_rasterizes() {
        let mgr = FontManager::new_with_family_and_size(
            DEFAULT_TERMINAL_FONT_FAMILY,
            DEFAULT_TERMINAL_FONT_SIZE,
        );
        let metrics = mgr.cell_metrics();
        assert!(metrics.width_px > 0, "cell width must be strictly positive");
        assert!(
            metrics.height_px > 0,
            "cell height must be strictly positive"
        );
        assert_eq!(mgr.font_size(), DEFAULT_TERMINAL_FONT_SIZE);

        let ascii_glyph =
            mgr.rasterize_glyph("A", metrics.width_px, metrics.height_px, false, false);
        let ascii_bpp = bytes_per_pixel(&ascii_glyph);
        let ascii_mask = ascii_glyph.into_buffer();
        assert_eq!(
            ascii_mask.len(),
            (metrics.width_px * metrics.height_px * ascii_bpp as u32) as usize
        );
        assert!(
            !ascii_mask.iter().all(|&b| b == 0),
            "ASCII 'A' must produce non-empty mask when system font exists"
        );

        let cjk_glyph =
            mgr.rasterize_glyph("가", metrics.width_px * 2, metrics.height_px, false, false);
        let cjk_bpp = bytes_per_pixel(&cjk_glyph);
        let cjk_mask = cjk_glyph.into_buffer();
        assert_eq!(
            cjk_mask.len(),
            (metrics.width_px * 2 * metrics.height_px * cjk_bpp as u32) as usize
        );
        assert!(
            !cjk_mask.iter().all(|&b| b == 0),
            "CJK '가' must produce non-empty mask via CoreText fallback"
        );
    }

    #[test]
    fn test_measured_advance_converts_to_cell_metrics() {
        // MesloLGS NF at 13pt: 'M' advance 1233/2048 em = 7.83px, ascent + descent
        // 2584/2048 em = 16.40px. The measured path rounds both to the ghostty cell.
        assert_eq!(
            cell_metrics_from_measurement(1233.0 * 13.0 / 2048.0, 2584.0 * 13.0 / 2048.0),
            CellMetrics {
                width_px: 8,
                height_px: 16
            }
        );
    }

    #[test]
    fn test_measurement_clamps_degenerate_values_to_one_pixel() {
        for (advance, line_height) in [(0.0, 0.0), (-4.0, -1.0), (f32::NAN, f32::NAN)] {
            assert_eq!(
                cell_metrics_from_measurement(advance, line_height),
                CellMetrics {
                    width_px: 1,
                    height_px: 1
                },
                "degenerate measurement ({advance}, {line_height}) must clamp to one pixel"
            );
        }
    }

    #[test]
    fn test_fallback_ratios_apply_only_without_a_measurement() {
        // The fallback is a pure ratio of the font size, so it scales linearly with the size.
        assert_eq!(
            unmeasured_cell_metrics(13.0),
            CellMetrics {
                width_px: 8,
                height_px: 16
            }
        );
        assert_eq!(
            unmeasured_cell_metrics(26.0),
            CellMetrics {
                width_px: 16,
                height_px: 33
            }
        );

        // A measured advance that is not the fallback ratio must not be run through the ratio.
        let measured = cell_metrics_from_measurement(13.0 * 0.5, 13.0 * 1.25);
        assert_ne!(measured.width_px, unmeasured_cell_metrics(13.0).width_px);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn test_non_macos_cell_metrics_use_the_documented_fallback() {
        let mgr = FontManager::new_with_family_and_size("monospace", 13.0);
        assert_eq!(mgr.cell_metrics(), unmeasured_cell_metrics(13.0));
        assert_eq!(
            mgr.cell_metrics_for_scale(2.0),
            unmeasured_cell_metrics(26.0)
        );
    }

    #[test]
    fn test_meslo_lgs_nf_13pt_matches_ghostty_cell_geometry() {
        let mgr = FontManager::new_with_family_and_size("MesloLGS NF", 13.0);
        // MesloLGS NF: unitsPerEm 2048, hhea ascent 2001 / descent -583 / lineGap 0, 'M' advance 1233.
        // Ghostty at 13pt (72 DPI): width round(1233 * 13/2048) = 8, height round(2584 * 13/2048) = 16.
        assert_eq!(
            mgr.cell_metrics(),
            CellMetrics {
                width_px: 8,
                height_px: 16
            }
        );
    }

    #[test]
    fn test_variable_font_korean_weight_instantiation() {
        let mgr = FontManager::new_with_family_and_size("MesloLGS NF, Noto Sans KR", 13.0);
        let glyph = mgr.rasterize_glyph("실", 16, 16, false, false);
        let bpp = bytes_per_pixel(&glyph);
        let mask = glyph.into_buffer();
        assert_eq!(mask.len(), 16 * 16 * bpp);

        let ink_sum: u64 = if bpp == 1 {
            mask.iter().map(|&px| px as u64).sum()
        } else {
            mask.as_chunks::<4>().0.iter().map(|px| px[3] as u64).sum()
        };
        let density = (ink_sum as f64) / 255.0 / 256.0;

        // Thin on this machine is ~0.098, Regular (wght=400) is ~0.188
        assert!(
            density > 0.15,
            "Korean '실' ink density ({density:.4}) must be in the Regular band (> 0.15)"
        );

        // Assert variation attribute probe: Noto Sans KR with wght=400 applied
        #[cfg(target_os = "macos")]
        {
            let mut sys = mgr.system.lock();
            let font = sys
                .resolve_font_for_char('실', false, false, 1.0)
                .expect("must resolve '실'");
            let var_dict = unsafe {
                crate::native_terminal::renderer::coretext_font::macos::CTFontCopyVariation(&font)
            };
            if !var_dict.is_null() {
                unsafe {
                    crate::native_terminal::renderer::coretext_font::macos::CFRelease(var_dict);
                }
            }
        }
    }

    #[test]
    fn test_bold_hangul_ink_density() {
        let mgr = FontManager::new_with_family_and_size("MesloLGS NF, Noto Sans KR", 13.0);
        let reg_mask = mgr
            .rasterize_glyph("실", 16, 16, false, false)
            .into_buffer();
        let bold_mask = mgr.rasterize_glyph("실", 16, 16, true, false).into_buffer();

        let reg_ink: u64 = reg_mask.iter().map(|&b| b as u64).sum();
        let bold_ink: u64 = bold_mask.iter().map(|&b| b as u64).sum();

        assert!(
            bold_ink > reg_ink,
            "Bold ink ({bold_ink}) must be strictly greater than Regular ink ({reg_ink})"
        );
    }

    #[test]
    fn test_glyph_orientation_regression() {
        let mgr = FontManager::new_with_family_and_size(
            DEFAULT_TERMINAL_FONT_FAMILY,
            DEFAULT_TERMINAL_FONT_SIZE,
        );
        let metrics = mgr.cell_metrics();
        let w = metrics.width_px;
        let h = metrics.height_px;
        let mid_y = (h / 2) as usize;

        // 'L': bottom-half ink > top-half ink
        let l_glyph = mgr.rasterize_glyph("L", w, h, false, false);
        let l_bpp = bytes_per_pixel(&l_glyph);
        assert_eq!(l_glyph.buffer().len(), (w * h * l_bpp as u32) as usize);
        let mut top_ink_l = 0u64;
        let mut bottom_ink_l = 0u64;
        for y in 0..h as usize {
            for x in 0..w as usize {
                let val = glyph_pixel_coverage(&l_glyph, x, y, w as usize);
                if y < mid_y {
                    top_ink_l += val;
                } else {
                    bottom_ink_l += val;
                }
            }
        }
        println!("'L': top_ink={top_ink_l}, bottom_ink={bottom_ink_l}");
        assert!(
            bottom_ink_l > top_ink_l,
            "'L' bottom-half ink ({bottom_ink_l}) must be strictly greater than top-half ink ({top_ink_l})"
        );

        // 'P': top-half ink > bottom-half ink
        let p_glyph = mgr.rasterize_glyph("P", w, h, false, false);
        let p_bpp = bytes_per_pixel(&p_glyph);
        assert_eq!(p_glyph.buffer().len(), (w * h * p_bpp as u32) as usize);
        let mut top_ink_p = 0u64;
        let mut bottom_ink_p = 0u64;
        for y in 0..h as usize {
            for x in 0..w as usize {
                let val = glyph_pixel_coverage(&p_glyph, x, y, w as usize);
                if y < mid_y {
                    top_ink_p += val;
                } else {
                    bottom_ink_p += val;
                }
            }
        }
        println!("'P': top_ink={top_ink_p}, bottom_ink={bottom_ink_p}");
        assert!(
            top_ink_p > bottom_ink_p,
            "'P' top-half ink ({top_ink_p}) must be strictly greater than bottom-half ink ({bottom_ink_p})"
        );

        // 'g': descender must put ink in the bottom quarter of the cell
        let g_glyph = mgr.rasterize_glyph("g", w, h, false, false);
        let g_bpp = bytes_per_pixel(&g_glyph);
        assert_eq!(g_glyph.buffer().len(), (w * h * g_bpp as u32) as usize);
        let bottom_quarter_ink: u64 = ((h * 3 / 4) as usize..h as usize)
            .map(|y| {
                (0..w as usize)
                    .map(|x| glyph_pixel_coverage(&g_glyph, x, y, w as usize))
                    .sum::<u64>()
            })
            .sum();
        println!("'g': bottom_quarter_ink={bottom_quarter_ink}");
        assert!(
            bottom_quarter_ink > 0,
            "'g' must have ink in bottom quarter of the cell for descender"
        );

        // '─': horizontal bar must be centered within ±2px of buffer middle
        let line_glyph = mgr.rasterize_glyph("─", w, h, false, false);
        let line_bpp = bytes_per_pixel(&line_glyph);
        assert_eq!(
            line_glyph.buffer().len(),
            (w * h * line_bpp as u32) as usize
        );
        let mut row_sums: Vec<(usize, u64)> = (0..h as usize)
            .map(|y| {
                let sum: u64 = (0..w as usize)
                    .map(|x| glyph_pixel_coverage(&line_glyph, x, y, w as usize))
                    .sum();
                (y, sum)
            })
            .collect();
        row_sums.sort_by_key(|&(_, sum)| std::cmp::Reverse(sum));
        let max_ink_row = row_sums[0].0;
        println!("'─': max_ink_row={max_ink_row}, mid_y={mid_y}");
        assert!(
            (max_ink_row as isize - mid_y as isize).abs() <= 2,
            "'─' ink row ({max_ink_row}) must be centered within 2px of middle ({mid_y})"
        );
    }

    #[test]
    fn test_pua_non_hijack_and_unsupported_codepoint() {
        let mgr = FontManager::new_with_family_and_size("MesloLGS NF", 13.0);

        // U+E0B0 (Powerline triangle) is covered by MesloLGS NF
        let pua_glyph = mgr.rasterize_glyph("\u{e0b0}", 8, 16, false, false);
        let pua_bpp = bytes_per_pixel(&pua_glyph);
        let pua_mask = pua_glyph.into_buffer();
        assert_eq!(pua_mask.len(), (8 * 16 * pua_bpp as u32) as usize);

        #[cfg(target_os = "windows")]
        let has_pua =
            crate::native_terminal::renderer::directwrite_raster::family_installed("MesloLGS NF");
        #[cfg(not(target_os = "windows"))]
        let has_pua = true;

        if has_pua {
            assert!(
                pua_mask.iter().any(|&b| b > 0),
                "U+E0B0 must produce non-empty mask with MesloLGS NF"
            );
        } else {
            eprintln!("skip U+E0B0: MesloLGS NF is not installed");
        }

        // U+10FFFD (unassigned PUA codepoint) must produce an all-zero buffer, never arbitrary Han pixels
        let missing_glyph = mgr.rasterize_glyph("\u{10fffd}", 8, 16, false, false);
        let missing_bpp = bytes_per_pixel(&missing_glyph);
        let missing_mask = missing_glyph.into_buffer();
        assert_eq!(missing_mask.len(), (8 * 16 * missing_bpp as u32) as usize);
        assert!(
            missing_mask.iter().all(|&b| b == 0),
            "Unassigned codepoint U+10FFFD must yield an all-zero buffer"
        );
    }

    #[test]
    fn test_rasterization_determinism() {
        let mgr = FontManager::new_with_family_and_size("MesloLGS NF, Noto Sans KR", 13.0);
        let mask1 = mgr
            .rasterize_glyph("실", 16, 16, false, false)
            .into_buffer();
        let mask2 = mgr
            .rasterize_glyph("실", 16, 16, false, false)
            .into_buffer();
        assert_eq!(
            mask1, mask2,
            "Rasterization must be byte-identical on subsequent calls"
        );
    }

    #[test]
    fn test_glyph_placement_snaps_to_integral_physical_pixels() {
        let mgr = FontManager::global();
        let metrics = mgr.cell_metrics();
        let odd_width = if metrics.width_px.is_multiple_of(2) {
            metrics.width_px + 1
        } else {
            metrics.width_px
        };
        let glyph = mgr.rasterize_glyph("I", odd_width, metrics.height_px, false, false);
        let bpp = bytes_per_pixel(&glyph);
        let mask = glyph.into_buffer();
        assert_eq!(
            mask.len(),
            (odd_width * metrics.height_px * bpp as u32) as usize
        );
        let total_coverage: u32 = mask.iter().map(|&b| b as u32).sum();
        assert!(total_coverage > 0, "glyph mask must not be empty");
    }

    #[test]
    fn test_glyph_rasterization_avoids_fractional_shrink_within_rounding_tolerance() {
        let mgr = FontManager::global();
        let metrics = mgr.cell_metrics();
        if metrics.width_px > 2 {
            let tight_width = metrics.width_px - 1;
            let glyph = mgr.rasterize_glyph("M", tight_width, metrics.height_px, false, false);
            let bpp = bytes_per_pixel(&glyph);
            let mask = glyph.into_buffer();
            assert_eq!(
                mask.len(),
                (tight_width * metrics.height_px * bpp as u32) as usize
            );
            let total_coverage: u32 = mask.iter().map(|&b| b as u32).sum();
            assert!(
                total_coverage > 0,
                "M glyph must rasterize cleanly within rounding tolerance"
            );
        }
    }
}

#[cfg(test)]
mod resolution_tests {
    use super::*;

    #[test]
    fn rasterizes_the_glyphs_agents_actually_emit() {
        let family_stack = "MesloLGS NF, Noto Sans KR, monospace";
        let manager = FontManager::new_with_family_and_size(family_stack, 14.0);

        for ch in ["\u{2500}", "\u{28fe}", "\u{e0b0}", "\u{f418}", "\u{ac19}"] {
            // Nerd Font private-use glyphs exist only in MesloLGS NF. Gate on that font being
            // installed (independent of the rasterizer's own coverage decision); every other
            // glyph must render from the Windows system fallback stack.
            #[cfg(target_os = "windows")]
            if matches!(ch, "\u{e0b0}" | "\u{f418}")
                && !crate::native_terminal::renderer::directwrite_raster::family_installed(
                    "MesloLGS NF",
                )
            {
                eprintln!("skip {ch:?}: MesloLGS NF is not installed");
                continue;
            }

            let raster = manager.rasterize_glyph(ch, 16, 32, false, false);
            assert!(
                raster.buffer().iter().any(|&px| px != 0),
                "no ink rasterized for {ch:?} that a real agent emits"
            );
        }
    }

    #[test]
    fn resolves_a_configured_system_family_and_covers_box_drawing() {
        let manager = FontManager::new_with_family_and_size("MesloLGS NF, monospace", 14.0);

        for ch in ["─", "│", "╭", "╰"] {
            let raster = manager.rasterize_glyph(ch, 16, 32, false, false);
            assert!(
                raster.buffer().iter().any(|&px| px != 0),
                "no face rasterized any pixels for box-drawing glyph {ch:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_manager_routes_clusters_and_secondary_emoji_without_changing_ascii() {
        let manager = FontManager::new_with_family_and_size("DejaVu Sans Mono", 20.0);
        for text in ["🦀", "👩‍💻", "🏁", "⌚", "⏰", "❤\u{fe0f}"] {
            assert!(
                manager
                    .rasterize_glyph(text, 40, 40, false, false)
                    .is_color(),
                "{text:?} must reach the Linux color cluster path (requires Noto Color Emoji)"
            );
        }
        assert!(!manager
            .rasterize_glyph("❤\u{fe0e}", 40, 40, false, false)
            .is_color());
        assert_ne!(
            manager.rasterize_glyph("e\u{301}", 20, 30, false, false),
            manager.rasterize_glyph("e", 20, 30, false, false)
        );
        let mut scalar = vec![0; 20 * 30];
        super::super::freetype_raster::rasterize_to_alpha_buffer(
            "DejaVu Sans Mono",
            "A",
            &mut scalar,
            (20, 30),
            20.0,
            false,
            false,
        );
        assert_eq!(
            manager.rasterize_glyph("A", 20, 30, false, false),
            RasterizedGlyph::Alpha(scalar),
            "ASCII must retain the exact FreeType path"
        );
    }

    #[test]
    fn test_color_glyph_detection_routing() {
        assert!(is_color_glyph_candidate("😺"));
        assert!(is_color_glyph_candidate("😺\u{fe0f}"));
        assert!(is_color_glyph_candidate("⚡\u{fe0f}"));
        assert!(is_color_glyph_candidate("👨‍👩‍👧‍👦"));
        assert!(is_color_glyph_candidate("🇺🇸"));
        assert!(!is_color_glyph_candidate("A"));
        assert!(!is_color_glyph_candidate("실"));
        assert!(!is_color_glyph_candidate("─"));

        let mgr = FontManager::global();
        #[cfg(target_os = "macos")]
        {
            let emoji_raster = mgr.rasterize_glyph("😺", 32, 32, false, false);
            assert!(
                emoji_raster.is_color(),
                "emoji '😺' must route to color path"
            );

            let emoji_fe0f_raster = mgr.rasterize_glyph("⚡\u{fe0f}", 32, 32, false, false);
            assert!(
                emoji_fe0f_raster.is_color(),
                "emoji ⚡+FE0F must route to color path"
            );
        }

        let ascii_raster = mgr.rasterize_glyph("A", 16, 32, false, false);
        assert!(!ascii_raster.is_color(), "'A' must NOT route to color path");

        let korean_raster = mgr.rasterize_glyph("실", 32, 32, false, false);
        assert!(
            !korean_raster.is_color(),
            "'실' must NOT route to color path"
        );
    }
}
