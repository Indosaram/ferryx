//! CoreText font resolution, variable font instantiation, and metrics derivation (macOS).

#[cfg(target_os = "macos")]
pub mod macos {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    use objc2_core_foundation::{
        kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFRange, CFRetained,
        CFString, CGFloat,
    };
    use objc2_core_text::{CTFont, CTFontSymbolicTraits};

    use crate::composition::CellMetrics;
    use ferryx_terminal_types::preferences::DEFAULT_TERMINAL_FONT_SIZE;

    #[repr(C)]
    pub struct CGSize {
        pub width: CGFloat,
        pub height: CGFloat,
    }

    pub type CGGlyph = u16;
    pub type UniChar = u16;

    extern "C" {
        pub fn CTFontGetAscent(font: &CTFont) -> CGFloat;
        pub fn CTFontGetDescent(font: &CTFont) -> CGFloat;
        pub fn CTFontGetLeading(font: &CTFont) -> CGFloat;
        pub fn CTFontGetSize(font: &CTFont) -> CGFloat;
        pub fn CTFontGetUnitsPerEm(font: &CTFont) -> u32;
        pub fn CTFontGetGlyphsForCharacters(
            font: &CTFont,
            characters: *const UniChar,
            glyphs: *mut CGGlyph,
            count: isize,
        ) -> bool;
        pub fn CTFontGetAdvancesForGlyphs(
            font: &CTFont,
            orientation: u32,
            glyphs: *const CGGlyph,
            advances: *mut CGSize,
            count: isize,
        ) -> f64;
        pub fn CTFontCopyVariationAxes(font: &CTFont) -> *const c_void;
        pub fn CTFontCopyVariation(font: &CTFont) -> *const c_void;
        pub fn CTFontCopyPostScriptName(font: &CTFont) -> CFRetained<CFString>;
        pub fn CTFontCopyFamilyName(font: &CTFont) -> CFRetained<CFString>;
        pub fn CTFontCopyFullName(font: &CTFont) -> CFRetained<CFString>;
        pub fn CTFontCreateCopyWithAttributes(
            font: &CTFont,
            size: CGFloat,
            matrix: *const c_void,
            attributes: *const c_void,
        ) -> CFRetained<CTFont>;
        pub fn CTFontCreateCopyWithSymbolicTraits(
            font: &CTFont,
            size: CGFloat,
            matrix: *const c_void,
            symTraitValue: u32,
            symTraitMask: u32,
        ) -> *const CTFont;
        pub fn CTFontDescriptorCreateWithAttributes(attributes: *const c_void) -> *const c_void;

        pub fn CFRelease(cf: *const c_void);
        pub fn CFArrayGetCount(theArray: *const c_void) -> isize;
        pub fn CFArrayGetValueAtIndex(theArray: *const c_void, idx: isize) -> *const c_void;
        pub fn CFDictionaryGetValue(theDict: *const c_void, key: *const c_void) -> *const c_void;
        pub fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            numValues: isize,
            keyCallBacks: *const c_void,
            valueCallBacks: *const c_void,
        ) -> *const c_void;
        pub fn CFNumberCreate(
            allocator: *const c_void,
            theType: isize,
            valuePtr: *const c_void,
        ) -> *const c_void;
        pub fn CFNumberGetValue(
            number: *const c_void,
            theType: isize,
            valuePtr: *mut c_void,
        ) -> bool;

        pub static kCTFontVariationAxisIdentifierKey: *const c_void;
        pub static kCTFontVariationAxisMinimumValueKey: *const c_void;
        pub static kCTFontVariationAxisMaximumValueKey: *const c_void;
        pub static kCTFontVariationAttribute: *const c_void;
    }

    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const K_CF_NUMBER_DOUBLE_TYPE: isize = 13;
    const WGHT_TAG: i64 = 0x77676874; // 'wght' = 2003265652
    pub const GLYPH_FONT_CACHE_MAX_ENTRIES: usize = 4096;
    const CELL_METRICS_CACHE_MAX_ENTRIES: usize = 64;
    const SCALED_PRIMARY_CACHE_MAX_ENTRIES: usize = 16;
    const FALLBACK_FONT_CACHE_MAX_ENTRIES: usize = 128;

    fn sanitize_scale(scale_factor: f32) -> f32 {
        if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        }
    }

    fn scale_cache_key(scale: f32) -> u32 {
        (scale * 1000.0).round().clamp(1.0, u32::MAX as f32) as u32
    }

    static LOGGED_ERROR: AtomicBool = AtomicBool::new(false);

    fn log_error_once(msg: &str) {
        if !LOGGED_ERROR.swap(true, Ordering::Relaxed) {
            tracing::warn!("CoreText font system error: {msg}");
        }
    }

    /// Fixed-pitch family that ships with every macOS install. Used whenever nothing the user
    /// configured is actually installed, so the grid is never measured from a proportional face.
    pub const PLATFORM_MONOSPACE_FAMILY: &str = "Menlo";

    static LOGGED_MISSING_FAMILIES: Mutex<Option<String>> = Mutex::new(None);

    /// `new()` re-runs on every font-size change, so only log a given set of missing families once.
    fn log_missing_families_once(missing: &[String]) {
        let joined = missing.join(", ");
        let mut last_logged = match LOGGED_MISSING_FAMILIES.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if last_logged.as_deref() != Some(joined.as_str()) {
            tracing::warn!(
                "CoreText: configured font families are not installed and were skipped: {joined}"
            );
            *last_logged = Some(joined);
        }
    }

    /// CSS-style generic keywords that reach us from the preference layer: the Rust default is
    /// `"monospace"` and the Ghostty importer appends it. CoreText knows nothing about these
    /// keywords (it hands back Helvetica for them), so they must map to a concrete family.
    fn is_generic_monospace_keyword(name: &str) -> bool {
        name.eq_ignore_ascii_case("monospace") || name.eq_ignore_ascii_case("ui-monospace")
    }

    /// `CTFontCreateWithName` never fails: for a name that is not installed CoreText silently
    /// substitutes the system default (Helvetica, proportional). Returns true only when the font
    /// really is the one asked for — by family, full or PostScript name, case-insensitively.
    pub fn font_matches_requested_name(font: &CTFont, requested: &str) -> bool {
        let requested = requested.trim();
        if requested.is_empty() {
            return false;
        }
        let names = unsafe {
            [
                CTFontCopyFamilyName(font).to_string(),
                CTFontCopyFullName(font).to_string(),
                CTFontCopyPostScriptName(font).to_string(),
            ]
        };
        names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(requested))
    }

    /// Test builds register all `.ttf` fixture fonts in `tests/fixtures/fonts` for this process
    /// when a matching family is not already installed on the machine, so rasterization and cell
    /// geometry tests resolve the same faces on every Mac (as `freetype_raster` does on Linux)
    /// instead of falling back to system fonts. An installed copy wins so two faces never share
    /// the family name.
    #[cfg(any(test, feature = "test-support"))]
    fn register_fixture_fonts() {
        extern "C" {
            fn CFURLCreateFromFileSystemRepresentation(
                allocator: *const c_void,
                buffer: *const u8,
                buf_len: isize,
                is_directory: bool,
            ) -> *const c_void;
            fn CTFontManagerRegisterFontsForURL(
                font_url: *const c_void,
                scope: u32,
                error: *mut *const c_void,
            ) -> bool;
        }
        const K_CT_FONT_MANAGER_SCOPE_PROCESS: u32 = 1;
        const FIXTURE_DIR: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../src-tauri/tests/fixtures/fonts"
        );
        static REGISTERED: std::sync::Once = std::sync::Once::new();
        REGISTERED.call_once(|| {
            let entries = std::fs::read_dir(FIXTURE_DIR)
                .unwrap_or_else(|e| panic!("failed to read fixture font dir {FIXTURE_DIR}: {e}"));
            let mut paths: Vec<std::path::PathBuf> = entries
                .filter_map(|entry| {
                    let path = entry.ok()?.path();
                    let is_ttf = path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("ttf"));
                    is_ttf.then_some(path)
                })
                .collect();
            paths.sort();
            assert!(
                !paths.is_empty(),
                "no .ttf fixture fonts found in {FIXTURE_DIR}"
            );
            for path in paths {
                let installed_family = match path.file_name().and_then(|n| n.to_str()) {
                    Some("NotoSansKR-Hangul-VF.ttf") => Some("Noto Sans KR"),
                    Some("MesloLGS-NF-Regular-subset.ttf") => Some("MesloLGS NF"),
                    _ => None,
                };
                if let Some(family) = installed_family {
                    let probe = unsafe {
                        CTFont::with_name(&CFString::from_str(family), 13.0, ptr::null())
                    };
                    if font_matches_requested_name(&probe, family) {
                        continue;
                    }
                }
                let path_str = path.to_str().expect("fixture font path must be UTF-8");
                // SAFETY: path_str is a valid byte buffer of the given length for the whole call.
                let url = unsafe {
                    CFURLCreateFromFileSystemRepresentation(
                        ptr::null(),
                        path_str.as_ptr(),
                        path_str.len() as isize,
                        false,
                    )
                };
                assert!(!url.is_null(), "CFURL for the fixture font {path_str}");
                // SAFETY: `url` is the live CFURL created above; a null error pointer is allowed.
                let registered = unsafe {
                    CTFontManagerRegisterFontsForURL(
                        url,
                        K_CT_FONT_MANAGER_SCOPE_PROCESS,
                        ptr::null_mut(),
                    )
                };
                unsafe { CFRelease(url) };
                assert!(registered, "CoreText rejected the fixture font {path_str}");
            }
        });
    }

    /// Keeps only the configured families CoreText can actually supply on this machine, mapping
    /// generic keywords to [`PLATFORM_MONOSPACE_FAMILY`] and dropping duplicates.
    ///
    /// Returns `(primary, remaining installed fallbacks)`. Missing families are excluded from the
    /// fallback list too: left in, they would resolve to Helvetica in `resolve_font_for_char`
    /// step 2 and hijack any glyph the primary face lacks.
    pub fn resolve_installed_families(
        family_names: &[String],
        font_size: f64,
    ) -> (String, Vec<String>) {
        let mut installed: Vec<String> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        for name in family_names {
            let candidate = if is_generic_monospace_keyword(name) {
                PLATFORM_MONOSPACE_FAMILY.to_string()
            } else {
                name.clone()
            };
            let cf_name = CFString::from_str(&candidate);
            let font = unsafe { CTFont::with_name(&cf_name, font_size, ptr::null()) };
            if font_matches_requested_name(&font, &candidate) {
                if !installed
                    .iter()
                    .any(|seen| seen.eq_ignore_ascii_case(&candidate))
                {
                    installed.push(candidate);
                }
            } else {
                missing.push(name.clone());
            }
        }
        if !missing.is_empty() {
            log_missing_families_once(&missing);
        }

        let mut installed = installed.into_iter();
        let primary = installed
            .next()
            .unwrap_or_else(|| PLATFORM_MONOSPACE_FAMILY.to_string());
        (primary, installed.collect())
    }

    /// Checks if the given font has a glyph mapping for character `ch`.
    pub fn font_has_glyph(font: &CTFont, ch: char) -> bool {
        let mut buf = [0u16; 2];
        let utf16 = ch.encode_utf16(&mut buf);
        let mut glyphs = [0u16; 2];
        let ok = unsafe {
            CTFontGetGlyphsForCharacters(
                font,
                utf16.as_ptr(),
                glyphs.as_mut_ptr(),
                utf16.len() as isize,
            )
        };
        ok && glyphs[0] != 0
    }

    /// Applies symbolic traits (bold, italic) to a CTFont.
    pub fn apply_traits(
        font: &CTFont,
        font_size: f64,
        bold: bool,
        italic: bool,
    ) -> CFRetained<CTFont> {
        let mut trait_value = 0u32;
        let mut trait_mask = 0u32;
        if bold {
            trait_value |= CTFontSymbolicTraits::TraitBold.0;
            trait_mask |= CTFontSymbolicTraits::TraitBold.0;
        }
        if italic {
            trait_value |= CTFontSymbolicTraits::TraitItalic.0;
            trait_mask |= CTFontSymbolicTraits::TraitItalic.0;
        }
        if trait_mask == 0 {
            return unsafe { CFRetained::retain(font.into()) };
        }

        let copy_ptr = unsafe {
            CTFontCreateCopyWithSymbolicTraits(
                font,
                font_size,
                ptr::null(),
                trait_value,
                trait_mask,
            )
        };
        if let Some(retained_ptr) = ptr::NonNull::new(copy_ptr as *mut CTFont) {
            unsafe { CFRetained::from_raw(retained_ptr) }
        } else {
            unsafe { CFRetained::retain(font.into()) }
        }
    }

    /// Inspects the variation axes of `font`, and if a `wght` axis is present,
    /// creates a font copy instantiated with `kCTFontVariationAttribute` = { "wght": target_weight }.
    pub fn apply_variable_weight(
        font: &CTFont,
        font_size: f64,
        target_weight: f64,
    ) -> CFRetained<CTFont> {
        let axes = unsafe { CTFontCopyVariationAxes(font) };
        if axes.is_null() {
            return unsafe { CFRetained::retain(font.into()) };
        }

        let mut wght_axis_id_val: Option<*const c_void> = None;
        let mut min_weight: f64 = 100.0;
        let mut max_weight: f64 = 900.0;

        let count = unsafe { CFArrayGetCount(axes) };
        for i in 0..count {
            let dict = unsafe { CFArrayGetValueAtIndex(axes, i) };
            if dict.is_null() {
                continue;
            }
            let id_val = unsafe { CFDictionaryGetValue(dict, kCTFontVariationAxisIdentifierKey) };
            if id_val.is_null() {
                continue;
            }
            let mut id_i64: i64 = 0;
            let ok = unsafe {
                CFNumberGetValue(
                    id_val,
                    K_CF_NUMBER_SINT64_TYPE,
                    &mut id_i64 as *mut _ as *mut c_void,
                )
            };
            if ok && id_i64 == WGHT_TAG {
                wght_axis_id_val = Some(id_val);
                let min_val =
                    unsafe { CFDictionaryGetValue(dict, kCTFontVariationAxisMinimumValueKey) };
                let max_val =
                    unsafe { CFDictionaryGetValue(dict, kCTFontVariationAxisMaximumValueKey) };
                if !min_val.is_null() {
                    let _ = unsafe {
                        CFNumberGetValue(
                            min_val,
                            K_CF_NUMBER_DOUBLE_TYPE,
                            &mut min_weight as *mut _ as *mut c_void,
                        )
                    };
                }
                if !max_val.is_null() {
                    let _ = unsafe {
                        CFNumberGetValue(
                            max_val,
                            K_CF_NUMBER_DOUBLE_TYPE,
                            &mut max_weight as *mut _ as *mut c_void,
                        )
                    };
                }
                break;
            }
        }

        let Some(id_val) = wght_axis_id_val else {
            unsafe { CFRelease(axes) };
            return unsafe { CFRetained::retain(font.into()) };
        };

        let clamped_weight = target_weight.clamp(min_weight, max_weight);
        let target_num = unsafe {
            CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_DOUBLE_TYPE,
                &clamped_weight as *const _ as *const c_void,
            )
        };

        let result = if !target_num.is_null() {
            let var_dict = unsafe {
                let keys = [id_val];
                let values = [target_num];
                CFDictionaryCreate(
                    ptr::null(),
                    keys.as_ptr(),
                    values.as_ptr(),
                    1,
                    &kCFTypeDictionaryKeyCallBacks as *const _ as *const c_void,
                    &kCFTypeDictionaryValueCallBacks as *const _ as *const c_void,
                )
            };
            if !var_dict.is_null() {
                let attr_dict = unsafe {
                    let keys = [kCTFontVariationAttribute];
                    let values = [var_dict];
                    CFDictionaryCreate(
                        ptr::null(),
                        keys.as_ptr(),
                        values.as_ptr(),
                        1,
                        &kCFTypeDictionaryKeyCallBacks as *const _ as *const c_void,
                        &kCFTypeDictionaryValueCallBacks as *const _ as *const c_void,
                    )
                };
                if !attr_dict.is_null() {
                    let desc = unsafe { CTFontDescriptorCreateWithAttributes(attr_dict) };
                    let copy = if !desc.is_null() {
                        let f = unsafe {
                            CTFontCreateCopyWithAttributes(font, font_size, ptr::null(), desc)
                        };
                        unsafe { CFRelease(desc) };
                        f
                    } else {
                        unsafe { CFRetained::retain(font.into()) }
                    };
                    unsafe {
                        CFRelease(attr_dict);
                        CFRelease(var_dict);
                        CFRelease(target_num);
                    }
                    copy
                } else {
                    unsafe {
                        CFRelease(var_dict);
                        CFRelease(target_num);
                        CFRetained::retain(font.into())
                    }
                }
            } else {
                unsafe {
                    CFRelease(target_num);
                    CFRetained::retain(font.into())
                }
            }
        } else {
            unsafe { CFRetained::retain(font.into()) }
        };

        unsafe { CFRelease(axes) };
        result
    }

    /// Returns `font` at exactly `point_size`, copying it only when the size differs.
    fn with_point_size(font: &CTFont, point_size: f64) -> CFRetained<CTFont> {
        if (unsafe { CTFontGetSize(font) } - point_size).abs() < 1e-3 {
            return unsafe { CFRetained::retain(font.into()) };
        }
        unsafe { CTFontCreateCopyWithAttributes(font, point_size, ptr::null(), ptr::null()) }
    }

    /// Creates a styled `CTFont` with symbolic traits and variable font weight applied.
    pub fn create_styled_font(
        family_name: &str,
        font_size: f64,
        bold: bool,
        italic: bool,
    ) -> CFRetained<CTFont> {
        let cf_name = CFString::from_str(family_name);
        let base = unsafe { CTFont::with_name(&cf_name, font_size, ptr::null()) };
        let with_traits = apply_traits(&base, font_size, bold, italic);
        let target_weight = if bold { 700.0 } else { 400.0 };
        apply_variable_weight(&with_traits, font_size, target_weight)
    }

    /// Full CoreText font subsystem holding primary styled fonts and a per-character fallback cache.
    pub struct CoreTextFontSystem {
        pub font_family: String,
        pub font_size: f32,
        pub family_names: Vec<String>,
        /// First configured family CoreText can actually supply here (else
        /// [`PLATFORM_MONOSPACE_FAMILY`]); the cell grid is measured from this face.
        pub resolved_primary_name: String,
        pub primary_regular: CFRetained<CTFont>,
        pub primary_bold: CFRetained<CTFont>,
        pub primary_italic: CFRetained<CTFont>,
        pub primary_bold_italic: CFRetained<CTFont>,
        pub configured_fallbacks: Vec<String>,
        pub cell_metrics_cache: HashMap<u32, CellMetrics>,
        /// Scaled primary quads `[regular, bold, italic, bold_italic]` keyed by `scale_cache_key`.
        /// Avoids re-instantiating scaled `CTFont` objects per character on Retina/HiDPI displays.
        pub scaled_primary_cache: HashMap<u32, [CFRetained<CTFont>; 4]>,
        /// Cached fallback `CTFont` instances keyed by `(name_or_ps_name, bold, italic, scale_key)`.
        pub fallback_font_cache: HashMap<(String, bool, bool, u32), CFRetained<CTFont>>,
        pub glyph_font_cache: HashMap<(char, bool, bool, u32), Option<CFRetained<CTFont>>>,
    }

    unsafe impl Send for CoreTextFontSystem {}
    unsafe impl Sync for CoreTextFontSystem {}

    impl CoreTextFontSystem {
        pub fn new(font_family: &str, font_size: f32) -> Self {
            let font_size = if font_size > 0.0 {
                font_size
            } else {
                DEFAULT_TERMINAL_FONT_SIZE
            };
            let family_names: Vec<String> = font_family
                .split(',')
                .map(|part| {
                    part.trim()
                        .trim_matches('\"')
                        .trim_matches('\'')
                        .trim()
                        .to_string()
                })
                .filter(|name| !name.is_empty())
                .collect();

            #[cfg(any(test, feature = "test-support"))]
            register_fixture_fonts();
            let fs = font_size as f64;
            let (primary_name, configured_fallbacks) =
                resolve_installed_families(&family_names, fs);
            let primary_regular = create_styled_font(&primary_name, fs, false, false);
            let primary_bold = create_styled_font(&primary_name, fs, true, false);
            let primary_italic = create_styled_font(&primary_name, fs, false, true);
            let primary_bold_italic = create_styled_font(&primary_name, fs, true, true);

            Self {
                font_family: font_family.to_string(),
                font_size,
                family_names,
                resolved_primary_name: primary_name,
                primary_regular,
                primary_bold,
                primary_italic,
                primary_bold_italic,
                configured_fallbacks,
                cell_metrics_cache: HashMap::new(),
                scaled_primary_cache: HashMap::new(),
                fallback_font_cache: HashMap::new(),
                glyph_font_cache: HashMap::new(),
            }
        }

        fn scaled_primary_quad(
            &mut self,
            scale: f32,
            scale_key: u32,
            effective_size: f64,
        ) -> [CFRetained<CTFont>; 4] {
            if (scale - 1.0).abs() < 1e-4 {
                return [
                    self.primary_regular.clone(),
                    self.primary_bold.clone(),
                    self.primary_italic.clone(),
                    self.primary_bold_italic.clone(),
                ];
            }
            if let Some(quad) = self.scaled_primary_cache.get(&scale_key) {
                return quad.clone();
            }
            let scale_face = |base: &CTFont, bold: bool| -> CFRetained<CTFont> {
                let ps_name = unsafe { CTFontCopyPostScriptName(base) }.to_string();
                let target_weight = if bold { 700.0 } else { 400.0 };
                let scaled_base = unsafe {
                    let cf_name = CFString::from_str(&ps_name);
                    CTFont::with_name(&cf_name, effective_size, ptr::null())
                };
                with_point_size(
                    &apply_variable_weight(&scaled_base, effective_size, target_weight),
                    effective_size,
                )
            };
            let quad = [
                scale_face(&self.primary_regular, false),
                scale_face(&self.primary_bold, true),
                scale_face(&self.primary_italic, false),
                scale_face(&self.primary_bold_italic, true),
            ];
            if self.scaled_primary_cache.len() >= SCALED_PRIMARY_CACHE_MAX_ENTRIES {
                self.scaled_primary_cache.clear();
            }
            self.scaled_primary_cache.insert(scale_key, quad.clone());
            quad
        }

        fn cached_configured_fallback(
            &mut self,
            family_name: &str,
            bold: bool,
            italic: bool,
            scale_key: u32,
            effective_size: f64,
        ) -> CFRetained<CTFont> {
            let cache_key = (family_name.to_string(), bold, italic, scale_key);
            if let Some(cached) = self.fallback_font_cache.get(&cache_key) {
                return cached.clone();
            }
            let created = with_point_size(
                &create_styled_font(family_name, effective_size, bold, italic),
                effective_size,
            );
            if self.fallback_font_cache.len() >= FALLBACK_FONT_CACHE_MAX_ENTRIES {
                self.fallback_font_cache.clear();
            }
            self.fallback_font_cache.insert(cache_key, created.clone());
            created
        }

        pub fn set_font_size(&mut self, font_size: f32) {
            if !(font_size.is_finite() && font_size > 0.0)
                || (self.font_size - font_size).abs() < 1e-4
            {
                return;
            }
            *self = Self::new(&self.font_family, font_size);
        }

        pub fn cell_metrics_for_scale(&mut self, scale_factor: f32) -> CellMetrics {
            let scale = sanitize_scale(scale_factor);
            let key = scale_cache_key(scale);
            if let Some(&cached) = self.cell_metrics_cache.get(&key) {
                return cached;
            }
            let effective_size = (self.font_size * scale) as f64;

            let font = if (scale - 1.0).abs() < 1e-4 {
                self.primary_regular.clone()
            } else {
                self.scaled_primary_quad(scale, key, effective_size)[0].clone()
            };

            let ascent = unsafe { CTFontGetAscent(&font) };
            let descent = unsafe { CTFontGetDescent(&font) };
            let leading = unsafe { CTFontGetLeading(&font) };

            let raw_height = ascent + descent + leading;
            let height_px = raw_height.round().max(1.0) as u32;

            let mut glyph: CGGlyph = 0;
            let unichar: UniChar = 'M' as u16;
            let has_glyph = unsafe { CTFontGetGlyphsForCharacters(&font, &unichar, &mut glyph, 1) };
            let width_px = if has_glyph && glyph != 0 {
                let mut advance = CGSize {
                    width: 0.0,
                    height: 0.0,
                };
                unsafe { CTFontGetAdvancesForGlyphs(&font, 0, &glyph, &mut advance, 1) };
                if advance.width > 0.0 {
                    advance.width.round().max(1.0) as u32
                } else {
                    (effective_size * 0.6).round().max(1.0) as u32
                }
            } else {
                (effective_size * 0.6).round().max(1.0) as u32
            };

            let metrics = CellMetrics {
                width_px,
                height_px,
            };
            if self.cell_metrics_cache.len() >= CELL_METRICS_CACHE_MAX_ENTRIES {
                self.cell_metrics_cache.clear();
            }
            self.cell_metrics_cache.insert(key, metrics);
            metrics
        }

        pub fn resolve_font_for_char(
            &mut self,
            ch: char,
            bold: bool,
            italic: bool,
            scale_factor: f32,
        ) -> Option<CFRetained<CTFont>> {
            let scale = sanitize_scale(scale_factor);
            let scale_key = scale_cache_key(scale);
            let key = (ch, bold, italic, scale_key);
            let effective_size = ((self.font_size * scale).max(1.0)) as f64;

            if let Some(cached) = self.glyph_font_cache.get(&key) {
                return cached.clone();
            }

            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Step 1: Check cached scaled primary faces based on requested style.
                let [reg, bld, ita, bld_ita] =
                    self.scaled_primary_quad(scale, scale_key, effective_size);
                let primary_candidates: [&CFRetained<CTFont>; 4] = match (bold, italic) {
                    (true, true) => [&bld_ita, &bld, &ita, &reg],
                    (true, false) => [&bld, &reg, &reg, &reg],
                    (false, true) => [&ita, &reg, &reg, &reg],
                    (false, false) => [&reg, &reg, &reg, &reg],
                };

                for candidate in primary_candidates {
                    if font_has_glyph(candidate, ch) {
                        return Some(candidate.clone());
                    }
                }

                // Step 2: User's remaining configured fallback families (cached per style/scale).
                let fallback_names = self.configured_fallbacks.clone();
                for family_name in &fallback_names {
                    let candidate = self.cached_configured_fallback(
                        family_name,
                        bold,
                        italic,
                        scale_key,
                        effective_size,
                    );
                    if font_has_glyph(&candidate, ch) {
                        return Some(candidate);
                    }
                }

                // Step 3: CoreText cascade-guided fallback (cached by PostScript name + style + scale).
                let mut buf = [0u16; 2];
                let utf16 = ch.encode_utf16(&mut buf);
                let cf_str = CFString::from_str(&ch.to_string());
                let range = CFRange {
                    location: 0,
                    length: utf16.len() as isize,
                };
                let base_font = match (bold, italic) {
                    (true, true) => &self.primary_bold_italic,
                    (true, false) => &self.primary_bold,
                    (false, true) => &self.primary_italic,
                    (false, false) => &self.primary_regular,
                };
                let fallback = unsafe { base_font.for_string(&cf_str, range) };
                let ps_name = unsafe { CTFontCopyPostScriptName(&fallback) }.to_string();

                if !ps_name.is_empty() && ps_name != "LastResort" && font_has_glyph(&fallback, ch) {
                    let fb_key = (ps_name, bold, italic, scale_key);
                    if let Some(cached) = self.fallback_font_cache.get(&fb_key) {
                        return Some(cached.clone());
                    }
                    let with_traits = apply_traits(&fallback, effective_size, bold, italic);
                    let target_weight = if bold { 700.0 } else { 400.0 };
                    let styled_fallback = with_point_size(
                        &apply_variable_weight(&with_traits, effective_size, target_weight),
                        effective_size,
                    );
                    if self.fallback_font_cache.len() >= FALLBACK_FONT_CACHE_MAX_ENTRIES {
                        self.fallback_font_cache.clear();
                    }
                    self.fallback_font_cache
                        .insert(fb_key, styled_fallback.clone());
                    return Some(styled_fallback);
                }

                None
            }));

            match result {
                Ok(opt) => {
                    // Every tier must hand the rasterizer a face at the cell's point size. The
                    // CoreText cascade inherits the 1x size of the primary it was asked from, and
                    // apply_traits / apply_variable_weight return their input unchanged when there
                    // is no trait or no wght axis, so without this the cascade face draws at
                    // font_size while the cell is sized for font_size * scale.
                    let opt = opt.map(|font| with_point_size(&font, effective_size));
                    if self.glyph_font_cache.len() >= GLYPH_FONT_CACHE_MAX_ENTRIES {
                        self.glyph_font_cache.clear();
                    }
                    self.glyph_font_cache.insert(key, opt.clone());
                    opt
                }
                Err(_) => {
                    log_error_once("panic during CoreText glyph font resolution");
                    None
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A family name no machine has installed, so CoreText substitutes Helvetica for it.
        const MISSING_FAMILY: &str = "Ferryx Definitely Not Installed 7f3a";

        fn font_named(name: &str) -> CFRetained<CTFont> {
            let cf_name = CFString::from_str(name);
            unsafe { CTFont::with_name(&cf_name, 13.0, ptr::null()) }
        }

        fn advance_of(font: &CTFont, ch: char) -> f64 {
            let unichar: UniChar = ch as u16;
            let mut glyph: CGGlyph = 0;
            assert!(
                unsafe { CTFontGetGlyphsForCharacters(font, &unichar, &mut glyph, 1) },
                "font has no glyph for {ch:?}"
            );
            let mut advance = CGSize {
                width: 0.0,
                height: 0.0,
            };
            unsafe { CTFontGetAdvancesForGlyphs(font, 0, &glyph, &mut advance, 1) };
            advance.width
        }

        #[test]
        fn detects_coretexts_silent_substitution_for_unknown_names() {
            assert!(!font_matches_requested_name(
                &font_named(MISSING_FAMILY),
                MISSING_FAMILY
            ));

            let menlo = font_named("Menlo");
            assert!(font_matches_requested_name(&menlo, "Menlo"));
            assert!(font_matches_requested_name(&menlo, "menlo"));
            assert!(font_matches_requested_name(&menlo, "Menlo-Regular"));
            assert!(!font_matches_requested_name(&menlo, "Monaco"));
            assert!(!font_matches_requested_name(&menlo, ""));
        }

        #[test]
        fn missing_primary_is_skipped_in_favour_of_the_first_installed_family() {
            let system = CoreTextFontSystem::new(&format!("{MISSING_FAMILY}, Menlo, Monaco"), 13.0);

            assert_eq!(system.resolved_primary_name, "Menlo");
            assert_eq!(system.configured_fallbacks, vec!["Monaco".to_string()]);
            assert!(font_matches_requested_name(
                &system.primary_regular,
                "Menlo"
            ));
        }

        #[test]
        fn generic_monospace_keyword_resolves_to_a_fixed_pitch_face() {
            // "monospace" is the preference-layer default and what the Ghostty importer appends.
            let system = CoreTextFontSystem::new("monospace", 13.0);
            assert_eq!(system.resolved_primary_name, PLATFORM_MONOSPACE_FAMILY);

            let font = &system.primary_regular;
            let (i, w, m) = (
                advance_of(font, 'i'),
                advance_of(font, 'W'),
                advance_of(font, 'M'),
            );
            assert!(
                (i - w).abs() < 1e-6 && (w - m).abs() < 1e-6,
                "expected fixed pitch, got i={i} W={w} M={m}"
            );
        }

        #[test]
        fn nothing_installed_falls_back_to_the_platform_monospace_family() {
            let system = CoreTextFontSystem::new(
                &format!("{MISSING_FAMILY}, {MISSING_FAMILY} Two, monospace"),
                13.0,
            );
            assert_eq!(system.resolved_primary_name, PLATFORM_MONOSPACE_FAMILY);
            assert!(system.configured_fallbacks.is_empty());

            let empty = CoreTextFontSystem::new("", 13.0);
            assert_eq!(empty.resolved_primary_name, PLATFORM_MONOSPACE_FAMILY);
        }

        #[test]
        fn missing_families_never_reach_the_configured_fallback_tier() {
            let system = CoreTextFontSystem::new(&format!("Menlo, {MISSING_FAMILY}, Monaco"), 13.0);
            assert_eq!(system.resolved_primary_name, "Menlo");
            assert_eq!(system.configured_fallbacks, vec!["Monaco".to_string()]);
        }

        #[test]
        fn cell_metrics_come_from_the_resolved_primary_at_every_scale() {
            let mut via_missing =
                CoreTextFontSystem::new(&format!("{MISSING_FAMILY}, monospace"), 13.0);
            let mut menlo = CoreTextFontSystem::new("Menlo", 13.0);
            for scale in [1.0_f32, 2.0] {
                assert_eq!(
                    via_missing.cell_metrics_for_scale(scale),
                    menlo.cell_metrics_for_scale(scale)
                );
            }
            // Helvetica's 'M' would give an 11px cell at 13pt; Menlo's gives 8px.
            assert_eq!(menlo.cell_metrics_for_scale(1.0).width_px, 8);
            assert_eq!(menlo.cell_metrics_cache.len(), 2);
            assert!(menlo.cell_metrics_cache.contains_key(&1000));
            assert!(menlo.cell_metrics_cache.contains_key(&2000));
        }

        #[test]
        fn retina_font_resolution_caches_by_scale_and_respects_entry_cap() {
            let mut system = CoreTextFontSystem::new("Menlo", 13.0);
            let first = system
                .resolve_font_for_char('A', false, false, 2.0)
                .expect("primary face at 2x");
            assert_eq!(system.glyph_font_cache.len(), 1);
            assert!(system
                .glyph_font_cache
                .contains_key(&('A', false, false, 2000)));
            let second = system
                .resolve_font_for_char('A', false, false, 2.0)
                .expect("cached face at 2x");
            assert_eq!(
                ptr::from_ref(&*first),
                ptr::from_ref(&*second),
                "2x Retina lookup must return the cached CTFont instance"
            );

            // Pre-fill the cache to the exact cap and verify the next miss evicts instead of
            // growing unboundedly.
            system.glyph_font_cache.clear();
            for i in 0..GLYPH_FONT_CACHE_MAX_ENTRIES {
                let ch = char::from_u32(0xAC00 + i as u32).unwrap();
                system
                    .glyph_font_cache
                    .insert((ch, false, false, 2000), None);
            }
            assert_eq!(system.glyph_font_cache.len(), GLYPH_FONT_CACHE_MAX_ENTRIES);
            let _ = system.resolve_font_for_char('Z', false, false, 2.0);
            assert_eq!(system.glyph_font_cache.len(), 1);
            assert!(system
                .glyph_font_cache
                .contains_key(&('Z', false, false, 2000)));
        }

        #[test]
        fn hangul_still_resolves_through_the_coretext_cascade() {
            let mut system = CoreTextFontSystem::new("monospace", 13.0);
            let font = system
                .resolve_font_for_char('한', false, false, 1.0)
                .expect("CoreText cascade must supply a Hangul face");
            assert!(font_has_glyph(&font, '한'));
        }

        #[test]
        fn every_resolution_tier_returns_the_effective_point_size() {
            // 'A' comes from the primary face, '这' (simplified-only) from the CoreText cascade.
            // Every combination must come back at font_size * scale; a 1x cascade face at 2x
            // draws CJK glyphs at half size inside the cell.
            let mut system = CoreTextFontSystem::new("Menlo", 13.0);
            for scale in [1.0_f32, 2.0] {
                for ch in ['A', '这', '한'] {
                    for (bold, italic) in [(false, false), (true, false), (false, true)] {
                        let font = system
                            .resolve_font_for_char(ch, bold, italic, scale)
                            .unwrap_or_else(|| panic!("no face for {ch:?}"));
                        let size = unsafe { CTFontGetSize(&font) };
                        assert!(
                            (size - 13.0 * scale as f64).abs() < 1e-3,
                            "{ch:?} bold={bold} italic={italic} scale={scale}: got {size}pt"
                        );
                    }
                }
            }
        }

        #[test]
        fn retina_scaled_primary_quad_and_fallback_cache_reuse_ctfont_across_distinct_chars() {
            let mut system = CoreTextFontSystem::new("Menlo", 13.0);
            let font_a = system
                .resolve_font_for_char('A', false, false, 2.0)
                .expect("primary A at 2x");
            let font_b = system
                .resolve_font_for_char('B', false, false, 2.0)
                .expect("primary B at 2x");
            assert_eq!(
                ptr::from_ref(&*font_a),
                ptr::from_ref(&*font_b),
                "distinct primary chars at 2x Retina must share the cached scaled CTFont"
            );
            assert!(system.scaled_primary_cache.contains_key(&2000));
        }

        #[test]
        #[ignore = "10WH benchmark"]
        fn bench_10wh_coretext_retina_font_resolve() {
            let mut system = CoreTextFontSystem::new("Menlo", 13.0);
            let t0 = std::time::Instant::now();
            let mut resolved = 0usize;
            for code in 0xAC00u32..(0xAC00 + 2000) {
                let ch = char::from_u32(code).unwrap();
                if system
                    .resolve_font_for_char(ch, false, false, 2.0)
                    .is_some()
                {
                    resolved += 1;
                }
            }
            for ascii in b' '..=b'~' {
                if system
                    .resolve_font_for_char(ascii as char, true, false, 2.0)
                    .is_some()
                {
                    resolved += 1;
                }
            }
            let elapsed = t0.elapsed();
            assert!(resolved > 2000);
            println!(
                "10WH_BENCH coretext_retina_font_resolve chars={} total_ms={:.2} per_char_us={:.2}",
                resolved,
                elapsed.as_secs_f64() * 1000.0,
                elapsed.as_secs_f64() * 1_000_000.0 / resolved as f64
            );
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub mod macos {}
