//! GDI draws white text into a zeroed 32-bit DIB; each pixel's green channel is the
//! 8-bit coverage value wgpu needs.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

const MAX_CACHED_HFONTS: usize = 64;
const MAX_INSTALLED_FAMILIES: usize = 256;

type Hdc = *mut c_void;
type Hbitmap = *mut c_void;
type Hfont = *mut c_void;
type Hgdiobj = *mut c_void;

const TRANSPARENT_MODE: i32 = 1;
const DIB_RGB_COLORS: u32 = 0;
const BI_RGB: u32 = 0;
const FW_NORMAL: i32 = 400;
const FW_BOLD: i32 = 700;
const DEFAULT_CHARSET: u32 = 1;
const OUT_TT_PRECIS: u32 = 4;
const CLIP_DEFAULT_PRECIS: u32 = 0;
const ANTIALIASED_QUALITY: u32 = 4;
const FIXED_PITCH: u32 = 1;
const FF_MODERN: u32 = 48;
const GGI_MARK_NONEXISTING_GLYPHS: u32 = 0x0001;
const GDI_ERROR: u32 = 0xFFFF_FFFF;
/// OpenType table tag `cmap` as the little-endian DWORD `GetFontData` expects.
const CMAP_TAG: u32 = u32::from_le_bytes(*b"cmap");

#[repr(C)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_pels_per_meter: i32,
    y_pels_per_meter: i32,
    clr_used: u32,
    clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 3],
}

#[repr(C)]
#[allow(non_snake_case, dead_code)]
struct LogFontW {
    lfHeight: i32,
    lfWidth: i32,
    lfEscapement: i32,
    lfOrientation: i32,
    lfWeight: i32,
    lfItalic: u8,
    lfUnderline: u8,
    lfStrikeOut: u8,
    lfCharSet: u8,
    lfOutPrecision: u8,
    lfClipPrecision: u8,
    lfQuality: u8,
    lfPitchAndFamily: u8,
    lfFaceName: [u16; 32],
}

#[repr(C)]
#[allow(non_snake_case)]
struct TextMetricW {
    tmHeight: i32,
    tmAscent: i32,
    tmDescent: i32,
    tmInternalLeading: i32,
    tmExternalLeading: i32,
    tmAveCharWidth: i32,
    tmMaxCharWidth: i32,
    tmWeight: i32,
    tmOverhang: i32,
    tmDigitizedAspectX: i32,
    tmDigitizedAspectY: i32,
    tmFirstChar: u16,
    tmLastChar: u16,
    tmDefaultChar: u16,
    tmBreakChar: u16,
    tmItalic: u8,
    tmUnderlined: u8,
    tmStruckOut: u8,
    tmPitchAndFamily: u8,
    tmCharSet: u8,
}

#[repr(C)]
struct Size {
    cx: i32,
    cy: i32,
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    fn DeleteDC(hdc: Hdc) -> i32;
    fn CreateDIBSection(
        hdc: Hdc,
        info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: *mut c_void,
        offset: u32,
    ) -> Hbitmap;
    fn DeleteObject(obj: Hgdiobj) -> i32;
    fn SelectObject(hdc: Hdc, obj: Hgdiobj) -> Hgdiobj;
    fn SetBkMode(hdc: Hdc, mode: i32) -> i32;
    fn SetTextColor(hdc: Hdc, color: u32) -> u32;
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strikeout: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch_and_family: u32,
        face: *const u16,
    ) -> Hfont;
    fn TextOutW(hdc: Hdc, x: i32, y: i32, text: *const u16, len: i32) -> i32;
    fn GdiFlush() -> i32;
    fn GetGlyphIndicesW(hdc: Hdc, lpstr: *const u16, c: i32, pgi: *mut u16, fl: u32) -> u32;
    fn GetFontData(hdc: Hdc, table: u32, offset: u32, buffer: *mut c_void, size: u32) -> u32;
    fn GetTextMetricsW(hdc: Hdc, lptm: *mut TextMetricW) -> i32;
    fn GetTextExtentPoint32W(hdc: Hdc, lpString: *const u16, c: i32, psizl: *mut Size) -> i32;
    fn EnumFontFamiliesExW(
        hdc: Hdc,
        lpLogfont: *const LogFontW,
        lpProc: unsafe extern "system" fn(*const LogFontW, *const c_void, u32, isize) -> i32,
        lParam: isize,
        dwFlags: u32,
    ) -> i32;
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn clean_family_name(raw: &str) -> &str {
    raw.trim().trim_matches(|c| c == '\'' || c == '"').trim()
}

const SYSTEM_FALLBACK_FAMILIES: &[&str] = &[
    "Malgun Gothic",
    "Microsoft YaHei",
    "Yu Gothic",
    "MS Gothic",
    "Segoe UI Symbol",
    "Segoe UI Emoji",
    "Cascadia Mono",
    "Consolas",
];

fn candidate_families<'a>(family_stack: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    let user_families = family_stack.split(',').filter_map(|candidate| {
        let cleaned = clean_family_name(candidate);
        if cleaned.is_empty() {
            None
        } else if cleaned.eq_ignore_ascii_case("monospace") {
            Some("Consolas")
        } else {
            Some(cleaned)
        }
    });

    let mut seen: Vec<&'a str> = Vec::new();
    user_families
        .chain(SYSTEM_FALLBACK_FAMILIES.iter().copied())
        .filter(move |&family| {
            if seen.iter().any(|s| s.eq_ignore_ascii_case(family)) {
                false
            } else {
                seen.push(family);
                true
            }
        })
}

/// Callback for `EnumFontFamiliesExW` existence check: sets the boolean flag and stops enumeration.
unsafe extern "system" fn enum_font_fam_ex_proc(
    _lpelfe: *const LogFontW,
    _lpntme: *const c_void,
    _font_type: u32,
    l_param: isize,
) -> i32 {
    let found = l_param as *mut bool;
    if !found.is_null() {
        *found = true;
    }
    0
}

/// Returns true for variation selectors and joiner format characters that do not carry standalone
/// `cmap` entries in Windows fonts (e.g. VS16 `U+FE0F` in `❤️`, ZWJ `U+200D` in `👩‍💻`).
fn is_ignorable_coverage_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0xFE0E | 0xFE0F | 0x200C | 0x200D | 0xE0100..=0xE01EF
    )
}

fn strip_variation_selectors(text: &str) -> String {
    text.chars()
        .filter(|&ch| !matches!(ch as u32, 0xFE0E | 0xFE0F | 0xE0100..=0xE01EF))
        .collect()
}

/// Returns true when a font family named `face` (NUL-terminated UTF-16) is installed.
/// GDI's `LOGFONTW.lfFaceName` holds at most 31 UTF-16 code units plus NUL, so longer names are
/// truncated to 31 units the same way `CreateFontW` does instead of failing unconditionally.
///
/// SAFETY: `dc` must be a valid device context handle.
unsafe fn family_exists(dc: Hdc, face: &[u16]) -> bool {
    let mut logfont = LogFontW {
        lfHeight: 0,
        lfWidth: 0,
        lfEscapement: 0,
        lfOrientation: 0,
        lfWeight: 0,
        lfItalic: 0,
        lfUnderline: 0,
        lfStrikeOut: 0,
        lfCharSet: DEFAULT_CHARSET as u8,
        lfOutPrecision: 0,
        lfClipPrecision: 0,
        lfQuality: 0,
        lfPitchAndFamily: 0,
        lfFaceName: [0u16; 32],
    };
    let units_without_nul = face.strip_suffix(&[0]).unwrap_or(face);
    let copy_len = units_without_nul.len().min(31);
    logfont.lfFaceName[..copy_len].copy_from_slice(&units_without_nul[..copy_len]);
    logfont.lfFaceName[copy_len] = 0;

    let mut found = false;
    EnumFontFamiliesExW(
        dc,
        &logfont,
        enum_font_fam_ex_proc,
        (&mut found as *mut bool) as isize,
        0,
    );
    found
}

fn be_u16(data: &[u8], offset: usize) -> Option<u16> {
    data.get(offset..offset + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
}

fn be_u32(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Returns true when a full-Unicode (format 12) subtable of the `cmap` table maps
/// `codepoint` to a real glyph. `GetGlyphIndicesW` works on UTF-16 code units and reports
/// every surrogate half as missing, so supplementary-plane coverage must read the cmap.
fn cmap_format12_covers(cmap: &[u8], codepoint: u32) -> bool {
    let Some(num_tables) = be_u16(cmap, 2) else {
        return false;
    };
    for index in 0..num_tables as usize {
        let record = 4 + index * 8;
        let (Some(platform), Some(encoding), Some(offset)) = (
            be_u16(cmap, record),
            be_u16(cmap, record + 2),
            be_u32(cmap, record + 4),
        ) else {
            return false;
        };
        let full_unicode = (platform == 3 && encoding == 10)
            || (platform == 0 && (encoding == 4 || encoding == 6));
        let subtable = offset as usize;
        if !full_unicode || be_u16(cmap, subtable) != Some(12) {
            continue;
        }
        let Some(num_groups) = be_u32(cmap, subtable + 12) else {
            continue;
        };
        for group in 0..num_groups as usize {
            let base = subtable + 16 + group * 12;
            let (Some(start), Some(end), Some(start_glyph)) = (
                be_u32(cmap, base),
                be_u32(cmap, base + 4),
                be_u32(cmap, base + 8),
            ) else {
                break;
            };
            if (start..=end).contains(&codepoint) {
                return start_glyph.wrapping_add(codepoint - start) != 0;
            }
        }
    }
    false
}

/// Codepoint-aware coverage check for the font currently selected into `dc`.
/// Variation selectors and joiners are ignored because Windows fonts do not map them in `cmap`.
/// BMP codepoints are checked via `GetGlyphIndicesW` and supplementary codepoints via `cmap`
/// format 12 so mixed clusters (e.g. emoji + combining/VS16) evaluate accurately.
///
/// SAFETY: `dc` must be a valid device context with a font selected.
unsafe fn selected_font_covers_codepoints(
    dc: Hdc,
    text: &[u16],
    cmap_scratch: &mut Vec<u8>,
    glyph_indices_scratch: &mut Vec<u16>,
) -> bool {
    let mut bmp_units: Vec<u16> = Vec::new();
    let mut supp_codepoints: Vec<u32> = Vec::new();
    for decoded in char::decode_utf16(text.iter().copied()) {
        let Ok(ch) = decoded else {
            return false;
        };
        if is_ignorable_coverage_char(ch) {
            continue;
        }
        let cp = ch as u32;
        if cp <= 0xFFFF {
            bmp_units.push(cp as u16);
        } else {
            supp_codepoints.push(cp);
        }
    }
    if bmp_units.is_empty() && supp_codepoints.is_empty() {
        return false;
    }
    if !bmp_units.is_empty() {
        glyph_indices_scratch.resize(bmp_units.len(), 0);
        let ret = GetGlyphIndicesW(
            dc,
            bmp_units.as_ptr(),
            bmp_units.len() as i32,
            glyph_indices_scratch.as_mut_ptr(),
            GGI_MARK_NONEXISTING_GLYPHS,
        );
        if ret == GDI_ERROR || glyph_indices_scratch.contains(&0xFFFF) {
            return false;
        }
    }
    if !supp_codepoints.is_empty() {
        let size = GetFontData(dc, CMAP_TAG, 0, std::ptr::null_mut(), 0);
        if size == GDI_ERROR || size == 0 {
            return false;
        }
        cmap_scratch.resize(size as usize, 0);
        if GetFontData(dc, CMAP_TAG, 0, cmap_scratch.as_mut_ptr().cast(), size) != size {
            return false;
        }
        if !supp_codepoints
            .iter()
            .all(|&cp| cmap_format12_covers(cmap_scratch, cp))
        {
            return false;
        }
    }
    true
}

struct CachedHfont {
    font: Hfont,
    last_used: u64,
}

/// Reusable per-process GDI rasterization state: caches the compatible DC,
/// scratch DIBSection keyed by `(width, height)`, installed-family probes,
/// and a bounded LRU of `HFONT` handles so glyph rasterization avoids
/// creating/destroying GDI handles on every character.
struct GdiRasterCache {
    dc: Hdc,
    bitmap: Hbitmap,
    old_bitmap: Hgdiobj,
    bits: *mut u32,
    width: u32,
    height: u32,
    installed_families: HashMap<String, bool>,
    fonts: HashMap<(String, i32, bool, bool), CachedHfont>,
    tick: u64,
    cmap_scratch: Vec<u8>,
    glyph_indices_scratch: Vec<u16>,
}

// SAFETY: Accessed exclusively while holding `GDI_CACHE` mutex; all GDI handles
// belong to this cache and are deselected/deleted in `Drop`.
unsafe impl Send for GdiRasterCache {}

impl Drop for GdiRasterCache {
    fn drop(&mut self) {
        // SAFETY: All handles were created by this cache and are not selected
        // outside of a locked rasterize call (except `self.bitmap` which is
        // deselected here before deletion).
        unsafe {
            if !self.dc.is_null() && !self.bitmap.is_null() {
                SelectObject(self.dc, self.old_bitmap);
                DeleteObject(self.bitmap);
                self.bitmap = std::ptr::null_mut();
                self.old_bitmap = std::ptr::null_mut();
                self.bits = std::ptr::null_mut();
            }
            for (_, entry) in self.fonts.drain() {
                if !entry.font.is_null() {
                    DeleteObject(entry.font);
                }
            }
            if !self.dc.is_null() {
                DeleteDC(self.dc);
                self.dc = std::ptr::null_mut();
            }
        }
    }
}

impl GdiRasterCache {
    fn new() -> Option<Self> {
        // SAFETY: `CreateCompatibleDC(null)` creates a memory DC compatible with the screen.
        let dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        if dc.is_null() {
            return None;
        }
        // SAFETY: `dc` is a valid memory DC.
        unsafe {
            SetBkMode(dc, TRANSPARENT_MODE);
            SetTextColor(dc, 0x00FF_FFFF);
        }
        Some(Self {
            dc,
            bitmap: std::ptr::null_mut(),
            old_bitmap: std::ptr::null_mut(),
            bits: std::ptr::null_mut(),
            width: 0,
            height: 0,
            installed_families: HashMap::new(),
            fonts: HashMap::new(),
            tick: 0,
            cmap_scratch: Vec::new(),
            glyph_indices_scratch: Vec::new(),
        })
    }

    unsafe fn ensure_dib(&mut self, width: u32, height: u32) -> bool {
        if !self.bitmap.is_null()
            && !self.bits.is_null()
            && self.width == width
            && self.height == height
        {
            std::ptr::write_bytes(self.bits, 0, (width as usize) * (height as usize));
            return true;
        }

        if !self.bitmap.is_null() {
            SelectObject(self.dc, self.old_bitmap);
            DeleteObject(self.bitmap);
            self.bitmap = std::ptr::null_mut();
            self.old_bitmap = std::ptr::null_mut();
            self.bits = std::ptr::null_mut();
            self.width = 0;
            self.height = 0;
        }

        let info = BitmapInfo {
            header: BitmapInfoHeader {
                size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                width: width as i32,
                // Negative height selects a top-down DIB so row 0 is the top scanline.
                height: -(height as i32),
                planes: 1,
                bit_count: 32,
                compression: BI_RGB,
                size_image: 0,
                x_pels_per_meter: 0,
                y_pels_per_meter: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [0; 3],
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(
            self.dc,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if bitmap.is_null() || bits.is_null() {
            if !bitmap.is_null() {
                DeleteObject(bitmap);
            }
            return false;
        }
        let old_bitmap = SelectObject(self.dc, bitmap);
        self.bitmap = bitmap;
        self.old_bitmap = old_bitmap;
        self.bits = bits as *mut u32;
        self.width = width;
        self.height = height;
        std::ptr::write_bytes(self.bits, 0, (width as usize) * (height as usize));
        true
    }

    unsafe fn family_exists_cached(&mut self, family: &str) -> bool {
        let key = family.to_ascii_lowercase();
        if let Some(&exists) = self.installed_families.get(&key) {
            return exists;
        }
        let exists = family_exists(self.dc, &wide(family));
        if self.installed_families.len() >= MAX_INSTALLED_FAMILIES {
            self.installed_families.clear();
        }
        self.installed_families.insert(key, exists);
        exists
    }

    unsafe fn get_or_create_font(
        &mut self,
        family: &str,
        effective_size: f32,
        bold: bool,
        italic: bool,
    ) -> Option<Hfont> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let size_tenths = (effective_size * 10.0).round() as i32;
        let key = (family.to_ascii_lowercase(), size_tenths, bold, italic);
        if let Some(entry) = self.fonts.get_mut(&key) {
            entry.last_used = tick;
            return Some(entry.font);
        }

        let face = wide(family);
        let font = CreateFontW(
            -(effective_size.round() as i32),
            0,
            0,
            0,
            if bold { FW_BOLD } else { FW_NORMAL },
            u32::from(italic),
            0,
            0,
            DEFAULT_CHARSET,
            OUT_TT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            FIXED_PITCH | FF_MODERN,
            face.as_ptr(),
        );
        if font.is_null() {
            return None;
        }

        if self.fonts.len() >= MAX_CACHED_HFONTS {
            if let Some(lru_key) = self
                .fonts
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            {
                if let Some(evicted) = self.fonts.remove(&lru_key) {
                    if !evicted.font.is_null() {
                        DeleteObject(evicted.font);
                    }
                }
            }
        }

        self.fonts.insert(
            key,
            CachedHfont {
                font,
                last_used: tick,
            },
        );
        Some(font)
    }

    /// Finds the first installed family in `family_stack` (or Windows system fallbacks)
    /// that covers every character in `glyphs`, leaves its cached `HFONT` selected into
    /// `self.dc`, and returns the `old_font` handle to restore after drawing.
    unsafe fn select_covering_font(
        &mut self,
        family_stack: &str,
        glyphs: &[u16],
        glyph_len: i32,
        font_size: f32,
        bold: bool,
        italic: bool,
    ) -> Option<Hgdiobj> {
        let effective_size = if font_size.is_finite() && font_size > 0.0 {
            font_size
        } else {
            14.0
        };
        let text_units = &glyphs[..glyph_len as usize];

        for resolved_family in candidate_families(family_stack) {
            if !self.family_exists_cached(resolved_family) {
                continue;
            }
            let Some(font) = self.get_or_create_font(resolved_family, effective_size, bold, italic)
            else {
                continue;
            };

            let old_font = SelectObject(self.dc, font);
            let all_covered = selected_font_covers_codepoints(
                self.dc,
                text_units,
                &mut self.cmap_scratch,
                &mut self.glyph_indices_scratch,
            );

            if !all_covered {
                SelectObject(self.dc, old_font);
                continue;
            }

            return Some(old_font);
        }

        None
    }
}

fn gdi_cache() -> Option<&'static Mutex<GdiRasterCache>> {
    static CACHE: OnceLock<Option<Mutex<GdiRasterCache>>> = OnceLock::new();
    CACHE
        .get_or_init(|| GdiRasterCache::new().map(Mutex::new))
        .as_ref()
}

#[cfg(all(test, target_os = "windows"))]
pub fn any_family_covers(stack: &str, text: &str) -> bool {
    let glyphs = wide(text);
    let glyph_len = glyphs.len().saturating_sub(1) as i32;
    if glyph_len == 0 {
        return false;
    }
    let Some(cache) = gdi_cache() else {
        return false;
    };
    let Ok(mut guard) = cache.lock() else {
        return false;
    };
    // SAFETY: `guard.dc` is valid and `old_font` is restored before releasing the lock.
    unsafe {
        if let Some(old_font) =
            guard.select_covering_font(stack, &glyphs, glyph_len, 14.0, false, false)
        {
            SelectObject(guard.dc, old_font);
            true
        } else {
            false
        }
    }
}

/// Test-only probe: is `family` installed? Independent of the coverage decision made by
/// `select_covering_font`, so tests can gate on the environment without mirroring the code.
#[cfg(all(test, target_os = "windows"))]
pub fn family_installed(family: &str) -> bool {
    // SAFETY: the DC is created and deleted here; no GDI objects are selected into it.
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        if dc.is_null() {
            return false;
        }
        let exists = family_exists(dc, &wide(family));
        DeleteDC(dc);
        exists
    }
}

/// The font and cell a glyph is rasterized for by [`rasterize_to_alpha_buffer`].
pub struct AlphaGlyphRequest<'a> {
    pub family: &'a str,
    pub width: u32,
    pub height: u32,
    pub font_size: f32,
    pub bold: bool,
    pub italic: bool,
}

pub fn rasterize_to_alpha_buffer(
    request: &AlphaGlyphRequest<'_>,
    text: &str,
    buffer: &mut [u8],
) -> bool {
    let &AlphaGlyphRequest {
        family,
        width,
        height,
        font_size,
        bold,
        italic,
    } = request;
    if width == 0 || height == 0 || buffer.len() < (width * height) as usize {
        return false;
    }

    let glyphs = wide(text);
    let glyph_len = glyphs.len().saturating_sub(1) as i32;
    if glyph_len == 0 {
        buffer.fill(0);
        return false;
    }

    let Some(cache) = gdi_cache() else {
        buffer.fill(0);
        return false;
    };
    let Ok(mut guard) = cache.lock() else {
        buffer.fill(0);
        return false;
    };

    // SAFETY: `guard` serializes all GDI calls on `guard.dc`, ensures the DIB
    // matches `(width, height)`, and restores `old_font` before returning.
    unsafe {
        if !guard.ensure_dib(width, height) {
            buffer.fill(0);
            return false;
        }

        let Some(old_font) =
            guard.select_covering_font(family, &glyphs, glyph_len, font_size, bold, italic)
        else {
            buffer.fill(0);
            return false;
        };

        TextOutW(guard.dc, 0, 0, glyphs.as_ptr(), glyph_len);
        GdiFlush();

        let pixels =
            std::slice::from_raw_parts(guard.bits as *const u32, (width * height) as usize);
        let mut inked = false;
        for (dst, px) in buffer.iter_mut().zip(pixels.iter()) {
            let coverage = ((px >> 8) & 0xFF) as u8;
            if coverage > 0 {
                inked = true;
            }
            *dst = (*dst).max(coverage);
        }
        // GDI `TextOutW` can emit no ink for BMP symbols followed by VS16/VS15 (`❤️`, `⚠️`).
        // Retry once with variation selectors stripped so the base glyph still renders cleanly.
        if !inked {
            let stripped = strip_variation_selectors(text);
            if !stripped.is_empty() && stripped != text {
                let fallback_glyphs = wide(&stripped);
                let fallback_len = fallback_glyphs.len().saturating_sub(1) as i32;
                if fallback_len > 0 && guard.ensure_dib(width, height) {
                    TextOutW(guard.dc, 0, 0, fallback_glyphs.as_ptr(), fallback_len);
                    GdiFlush();
                    let pixels = std::slice::from_raw_parts(
                        guard.bits as *const u32,
                        (width * height) as usize,
                    );
                    for (dst, px) in buffer.iter_mut().zip(pixels.iter()) {
                        let coverage = ((px >> 8) & 0xFF) as u8;
                        if coverage > 0 {
                            inked = true;
                        }
                        *dst = (*dst).max(coverage);
                    }
                }
            }
        }
        SelectObject(guard.dc, old_font);
        inked
    }
}

/// Measures real monospace cell advance (`'M'`) and line height (`tmHeight + tmExternalLeading`)
/// in physical pixels for the first installed **requested** family (or monospace fallback
/// `Consolas` / `Cascadia Mono`) in `family_stack` at `font_size` pixels. Never falls through to
/// proportional CJK fallback faces (e.g. `Malgun Gothic`) for primary grid pitch, and samples at
/// 4x to reduce integer rounding before scaling back to `font_size`.
pub fn measure_cell_metrics(family_stack: &str, font_size: f32) -> Option<(f32, f32)> {
    if !font_size.is_finite() || font_size <= 0.0 {
        return None;
    }
    let cache = gdi_cache()?;
    let Ok(mut guard) = cache.lock() else {
        return None;
    };
    let sample_px = (font_size * 4.0).round().clamp(16.0, 256.0);
    let scale = font_size / sample_px;
    let probe: [u16; 1] = ['M' as u16];
    let mut requested: Vec<&str> = Vec::new();
    for candidate in family_stack.split(',') {
        let cleaned = clean_family_name(candidate);
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.eq_ignore_ascii_case("monospace") || cleaned.eq_ignore_ascii_case("ui-monospace")
        {
            for mono in ["Consolas", "Cascadia Mono"] {
                if !requested.iter().any(|s| s.eq_ignore_ascii_case(mono)) {
                    requested.push(mono);
                }
            }
        } else if !requested.iter().any(|s| s.eq_ignore_ascii_case(cleaned)) {
            requested.push(cleaned);
        }
    }
    for mono in ["Consolas", "Cascadia Mono"] {
        if !requested.iter().any(|s| s.eq_ignore_ascii_case(mono)) {
            requested.push(mono);
        }
    }
    // SAFETY: `guard` serializes all GDI calls on `guard.dc` and restores `old_font`.
    unsafe {
        for resolved_family in requested {
            if !guard.family_exists_cached(resolved_family) {
                continue;
            }
            let Some(font) = guard.get_or_create_font(resolved_family, sample_px, false, false)
            else {
                continue;
            };
            let old_font = SelectObject(guard.dc, font);
            let mut tm: TextMetricW = std::mem::zeroed();
            let mut sz = Size { cx: 0, cy: 0 };
            let got_tm = GetTextMetricsW(guard.dc, &mut tm) != 0;
            let got_ext = GetTextExtentPoint32W(guard.dc, probe.as_ptr(), 1, &mut sz) != 0;
            SelectObject(guard.dc, old_font);
            if !got_tm || !got_ext || sz.cx <= 0 {
                continue;
            }
            let line_px = (tm.tmAscent + tm.tmDescent + tm.tmExternalLeading.max(0))
                .max(tm.tmHeight + tm.tmExternalLeading.max(0));
            if line_px <= 0 {
                continue;
            }
            let advance_px = (sz.cx as f32) * scale;
            // Ceil fractional line height so the cell never clips a font's ascent + descent.
            let line_height_px = ((line_px as f32) * scale).ceil();
            if advance_px.is_finite()
                && advance_px > 0.0
                && line_height_px.is_finite()
                && line_height_px > 0.0
            {
                return Some((advance_px, line_height_px));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_candidate_families_fallback_order_and_deduplication() {
        let candidates: Vec<&str> =
            candidate_families("MesloLGS NF, 'Noto Sans KR', monospace").collect();
        assert_eq!(
            &candidates[..3],
            ["MesloLGS NF", "Noto Sans KR", "Consolas"]
        );
        let fallback_tail: Vec<&str> = SYSTEM_FALLBACK_FAMILIES
            .iter()
            .copied()
            .filter(|family| *family != "Consolas")
            .collect();
        assert_eq!(&candidates[3..], fallback_tail.as_slice());

        let deduped: Vec<&str> =
            candidate_families("malgun gothic, CONSOLAS, Malgun Gothic").collect();
        assert_eq!(&deduped[..2], ["malgun gothic", "CONSOLAS"]);
        assert!(!deduped[2..].iter().any(|family| {
            family.eq_ignore_ascii_case("malgun gothic") || family.eq_ignore_ascii_case("consolas")
        }));
        assert_eq!(deduped.len(), SYSTEM_FALLBACK_FAMILIES.len());
    }

    #[test]
    fn test_system_fallback_covers_korean_on_windows() {
        assert!(
            family_installed("Malgun Gothic"),
            "the Windows test baseline requires the Malgun Gothic font"
        );
        assert!(any_family_covers("monospace", "가"));
        assert!(!any_family_covers("monospace", "\u{10fffd}"));
    }

    #[test]
    fn test_supplementary_plane_glyph_is_covered_and_inked() {
        assert!(
            family_installed("Segoe UI Emoji"),
            "the Windows test baseline requires the Segoe UI Emoji font"
        );
        assert!(any_family_covers("monospace", "\u{1F600}"));

        let mut buf = vec![0u8; 32 * 32];
        let inked = rasterize_to_alpha_buffer(
            &AlphaGlyphRequest {
                family: "monospace",
                width: 32,
                height: 32,
                font_size: 20.0,
                bold: false,
                italic: false,
            },
            "\u{1F600}",
            &mut buf,
        );
        assert!(inked, "U+1F600 must rasterize ink through the GDI path");
        assert!(buf.iter().any(|&b| b > 0));
    }

    #[test]
    fn test_cmap_format12_lookup() {
        // cmap header (version 0, 1 table) + record (3, 10, offset 12) + format 12 subtable
        // with one group mapping U+1F600..=U+1F601 to glyphs 0 and 1.
        let mut cmap = vec![0, 0, 0, 1, 0, 3, 0, 10, 0, 0, 0, 12];
        cmap.extend_from_slice(&[0, 12, 0, 0]);
        cmap.extend_from_slice(&28u32.to_be_bytes());
        cmap.extend_from_slice(&0u32.to_be_bytes());
        cmap.extend_from_slice(&1u32.to_be_bytes());
        cmap.extend_from_slice(&0x1F600u32.to_be_bytes());
        cmap.extend_from_slice(&0x1F601u32.to_be_bytes());
        cmap.extend_from_slice(&0u32.to_be_bytes());
        assert!(
            !cmap_format12_covers(&cmap, 0x1F600),
            "glyph 0 is .notdef, not coverage"
        );
        assert!(cmap_format12_covers(&cmap, 0x1F601));
        assert!(!cmap_format12_covers(&cmap, 0x1F602));
        assert!(
            !cmap_format12_covers(&cmap[..10], 0x1F601),
            "truncated tables must not panic"
        );
    }

    #[test]
    fn test_rasterize_korean_with_fallback() {
        let mut buf = vec![0u8; 16 * 16];
        let inked = rasterize_to_alpha_buffer(
            &AlphaGlyphRequest {
                family: "monospace",
                width: 16,
                height: 16,
                font_size: 14.0,
                bold: false,
                italic: false,
            },
            "가",
            &mut buf,
        );
        assert!(inked);
        assert!(buf.iter().any(|&b| b > 0));

        let mut blank_buf = vec![0u8; 16 * 16];
        let blank_inked = rasterize_to_alpha_buffer(
            &AlphaGlyphRequest {
                family: "monospace",
                width: 16,
                height: 16,
                font_size: 14.0,
                bold: false,
                italic: false,
            },
            "\u{10fffd}",
            &mut blank_buf,
        );
        assert!(!blank_inked);
        assert!(blank_buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn test_variation_selector_filtering_and_metrics() {
        assert!(is_ignorable_coverage_char('\u{FE0F}'));
        assert!(is_ignorable_coverage_char('\u{FE0E}'));
        assert!(is_ignorable_coverage_char('\u{200D}'));
        assert!(!is_ignorable_coverage_char('❤'));
        assert_eq!(strip_variation_selectors("❤\u{FE0F}"), "❤");
        assert!(any_family_covers("monospace", "❤\u{FE0F}"));
        let (adv, lh) = measure_cell_metrics("Consolas, monospace", 14.0)
            .expect("Consolas cell metrics must measure on Windows");
        assert!(adv > 0.0 && lh > 0.0);
    }
}
