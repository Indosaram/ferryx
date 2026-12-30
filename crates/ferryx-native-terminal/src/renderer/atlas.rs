//! Bounded glyph atlas texture management and UV coordinates cache.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

use super::font_manager::FontManager;
use super::rasterizer::{rasterize_glyph_with_scale, RasterizedGlyph};
use super::types::{GlyphAtlasStats, RendererConfig};
use crate::error::NativeTerminalError;
use crate::snapshot::CellText;

const BASE_DIMENSION: u32 = 1024;
/// Maximum number of array layers allocated in the `D2Array` glyph atlas.
pub const ATLAS_MAX_PAGES: u32 = 4;
/// Mask texel (R8) plus color texel (RGBA8).
const BYTES_PER_ATLAS_TEXEL: usize = 1 + 4;

/// Clamps [`ATLAS_MAX_PAGES`] to the device's `max_texture_array_layers`,
/// always yielding at least 1 page for safe single-layer fallback.
pub fn effective_layer_count(max_texture_array_layers: u32) -> u32 {
    ATLAS_MAX_PAGES.min(max_texture_array_layers.max(1))
}

/// Layers to allocate for a texture that shaders sample as `D2Array`. wgpu's GL backend picks the
/// texture target from the layer count and makes a single-layer texture `TEXTURE_2D`, which an
/// array sampler reads as black, so GL gets a spare layer that no view exposes.
pub(super) fn array_texture_layers(device: &wgpu::Device, layers: u32) -> u32 {
    if layers == 1 && device.adapter_info().backend == wgpu::Backend::Gl {
        2.min(device.limits().max_texture_array_layers.max(1))
    } else {
        layers
    }
}

/// Generations are unique across every atlas in the process, so a row cache that moves to a
/// different shared atlas can never mistake that atlas's UVs for the ones it cached.
fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
thread_local! {
    static RASTERIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Glyph rasterizations performed on the calling thread.
#[cfg(test)]
pub fn rasterization_count() -> usize {
    RASTERIZATIONS.with(std::cell::Cell::get)
}

/// Identity of a glyph in a shared atlas's live-glyph bookkeeping.
pub fn glyph_key_hash(text: &str, bold: bool, italic: bool) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (text, bold, italic).hash(&mut hasher);
    hasher.finish()
}

/// Slots that fit an atlas of `dimension` whatever order and mix of narrow and wide glyphs
/// arrive in: every glyph is one cell tall and at most two cells wide.
fn worst_case_slots(dimension: u32, config: &RendererConfig) -> usize {
    let rows = dimension / config.cell_height_px;
    let per_row = (dimension + 1) / (config.cell_width_px * 2 + 1);
    rows as usize * per_row as usize
}

/// Everything a rasterized glyph depends on besides its [`GlyphKey`]. Renderers whose keys
/// are equal produce byte-identical rasters, so they share one atlas.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GlyphAtlasKey {
    font_family: String,
    font_size_bits: u32,
    cell_width_px: u32,
    cell_height_px: u32,
    scale_factor_bits: u32,
}

impl GlyphAtlasKey {
    pub fn for_config(config: &RendererConfig) -> Self {
        let fonts = FontManager::global();
        Self {
            font_family: fonts.font_family().to_owned(),
            font_size_bits: fonts.font_size().to_bits(),
            cell_width_px: config.cell_width_px,
            cell_height_px: config.cell_height_px,
            scale_factor_bits: config.device_scale_factor.to_bits(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub text: CellText,
    pub bold: bool,
    pub italic: bool,
}

/// Borrowed view of a [`GlyphKey`] so lookups need no allocation. Hash and equality
/// match the derived `GlyphKey` impls field for field, as `Borrow` requires.
pub trait GlyphKeyView {
    fn view(&self) -> (&str, bool, bool);
}

impl GlyphKeyView for GlyphKey {
    fn view(&self) -> (&str, bool, bool) {
        (self.text.as_str(), self.bold, self.italic)
    }
}

impl GlyphKeyView for (&str, bool, bool) {
    fn view(&self) -> (&str, bool, bool) {
        *self
    }
}

impl<'a> Borrow<dyn GlyphKeyView + 'a> for GlyphKey {
    fn borrow(&self) -> &(dyn GlyphKeyView + 'a) {
        self
    }
}

impl Hash for dyn GlyphKeyView + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.view().hash(state);
    }
}

impl PartialEq for dyn GlyphKeyView + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.view() == other.view()
    }
}

impl Eq for dyn GlyphKeyView + '_ {}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AtlasEntry {
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
    pub width: u32,
    pub height: u32,
    pub layer: u32,
    pub is_color: bool,
}

/// One rasterization/classification retained for both fit and recovery insertion.
pub struct PreparedGlyph {
    pub key: GlyphKey,
    width: u32,
    height: u32,
    raster: Option<RasterizedGlyph>,
}

impl PreparedGlyph {
    pub fn new(key: GlyphKey, is_wide: bool, config: &RendererConfig) -> Self {
        let width = config.cell_width_px * if is_wide { 2 } else { 1 };
        let height = config.cell_height_px;
        let raster = if key.text.is_empty() || key.text.chars().all(char::is_whitespace) {
            None
        } else {
            #[cfg(test)]
            RASTERIZATIONS.with(|count| count.set(count.get() + 1));
            let raster = rasterize_glyph_with_scale(
                &key.text,
                width,
                height,
                key.bold,
                key.italic,
                config.device_scale_factor,
            );
            // Color rasters retain their slots even when all bytes are zero.
            (raster.is_color() || raster.buffer().iter().any(|&b| b != 0)).then_some(raster)
        };
        Self {
            key,
            width,
            height,
            raster,
        }
    }
}

#[derive(Default)]
pub struct PreparedGlyphs {
    ordered: Vec<PreparedGlyph>,
    by_key: HashMap<GlyphKey, usize>,
}

impl PreparedGlyphs {
    pub fn add(&mut self, key: GlyphKey, is_wide: bool, config: &RendererConfig) {
        if !self.by_key.contains_key(&key) {
            self.by_key.insert(key.clone(), self.ordered.len());
            self.ordered.push(PreparedGlyph::new(key, is_wide, config));
        }
    }

    pub fn get(&self, key: &GlyphKey) -> &PreparedGlyph {
        &self.ordered[self.by_key[key]]
    }

    /// Live-glyph identities of the glyphs that occupy an atlas slot.
    fn slot_hashes(&self) -> impl Iterator<Item = u64> + '_ {
        self.ordered
            .iter()
            .filter(|g| g.raster.is_some())
            .map(|g| glyph_key_hash(&g.key.text, g.key.bold, g.key.italic))
    }

    pub fn fitting_dimension(
        &self,
        current: u32,
        maximum: u32,
        layer_count: u32,
    ) -> Result<u32, NativeTerminalError> {
        let layers = layer_count.max(1) as usize;
        let mut candidate = current.min(maximum);
        loop {
            let mut shelves = vec![Shelf::default(); layers];
            if self.ordered.iter().all(|g| {
                g.raster.is_none()
                    || shelves
                        .iter_mut()
                        .any(|shelf| shelf.place(g.width, g.height, candidate).is_some())
            }) {
                return Ok(candidate);
            }
            if candidate == maximum {
                return Err(NativeTerminalError::LimitExceeded);
            }
            candidate = candidate.saturating_mul(2).min(maximum);
        }
    }
}

/// Simulation and real uploads share this placement operation. Failure never mutates shelves.
#[derive(Clone, Copy, Debug, Default)]
struct Shelf {
    x: u32,
    y: u32,
    height: u32,
}

impl Shelf {
    fn place(&mut self, width: u32, height: u32, dimension: u32) -> Option<[u32; 2]> {
        if width > dimension || height > dimension {
            return None;
        }
        let mut next = *self;
        if next.x.checked_add(width)? > dimension {
            next.x = 0;
            next.y = next.y.checked_add(next.height)?;
            next.height = 0;
        }
        if next.y.checked_add(height)? > dimension {
            return None;
        }
        let origin = [next.x, next.y];
        next.x = next.x.checked_add(width)?.checked_add(1)?;
        next.height = next.height.max(height);
        *self = next;
        Some(origin)
    }
}

#[derive(Clone, Debug, Default)]
struct AtlasPage {
    shelf: Shelf,
    last_used_frame: u64,
    entries: HashSet<GlyphKey>,
}

pub struct GlyphAtlas {
    pub mask_texture: wgpu::Texture,
    pub mask_view: wgpu::TextureView,
    pub color_texture: wgpu::Texture,
    pub color_view: wgpu::TextureView,
    pub sampler: wgpu::Sampler,
    pub generation: u64,
    entries: HashMap<GlyphKey, AtlasEntry>,
    pages: Vec<AtlasPage>,
    pub layer_count: u32,
    current_frame: u64,
    pub dimension: u32,
    pub max_dimension: u32,
    upload_scratch: Vec<u8>,
    #[cfg(test)]
    pub growth_count: usize,
    #[cfg(test)]
    pub fail_after_insertions: Option<usize>,
}

/// The glyph shader reads only mask coverage, which a subpixel raster keeps in its alpha byte.
fn subpixel_coverage_to_r8(rgba: &[u8], scratch: &mut Vec<u8>) {
    scratch.clear();
    scratch.extend(rgba.chunks_exact(4).map(|texel| texel[3]));
}

impl GlyphAtlas {
    pub fn new(device: &wgpu::Device) -> Self {
        let layer_count = effective_layer_count(device.limits().max_texture_array_layers);
        Self::with_dimension_and_layers(
            device,
            BASE_DIMENSION.min(device.limits().max_texture_dimension_2d),
            layer_count,
        )
    }

    #[cfg(test)]
    fn new_with_layers(device: &wgpu::Device, dimension: u32, layer_count: u32) -> Self {
        Self::with_dimension_and_layers(
            device,
            dimension.min(device.limits().max_texture_dimension_2d),
            layer_count
                .max(1)
                .min(device.limits().max_texture_array_layers.max(1)),
        )
    }

    #[cfg(test)]
    pub fn reset_layers_for_test(
        &mut self,
        device: &wgpu::Device,
        dimension: u32,
        layer_count: u32,
    ) {
        *self = Self::new_with_layers(device, dimension, layer_count);
    }

    fn with_dimension_and_layers(device: &wgpu::Device, dimension: u32, layer_count: u32) -> Self {
        let layers = layer_count.max(1);
        let descriptor = wgpu::TextureDescriptor {
            label: Some("Ferryx Glyph Atlas Mask Texture"),
            size: wgpu::Extent3d {
                width: dimension,
                height: dimension,
                depth_or_array_layers: array_texture_layers(device, layers),
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        };
        let view_desc = wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            array_layer_count: Some(layers),
            ..Default::default()
        };
        let mask_texture = device.create_texture(&descriptor);
        let mask_view = mask_texture.create_view(&view_desc);
        let color_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Ferryx Glyph Atlas Color Texture"),
            format: wgpu::TextureFormat::Rgba8Unorm,
            ..descriptor
        });
        let color_view = color_texture.create_view(&view_desc);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Ferryx Glyph Atlas Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        Self {
            mask_texture,
            mask_view,
            color_texture,
            color_view,
            sampler,
            generation: next_generation(),
            entries: HashMap::new(),
            pages: vec![AtlasPage::default(); layers as usize],
            layer_count: layers,
            current_frame: 1,
            dimension,
            max_dimension: device.limits().max_texture_dimension_2d,
            upload_scratch: Vec::new(),
            #[cfg(test)]
            growth_count: 0,
            #[cfg(test)]
            fail_after_insertions: None,
        }
    }

    /// Advances the atlas frame clock so pages untouched this frame become LRU-evictable
    /// on overflow while pages used this frame remain protected mid-frame.
    pub fn begin_frame(&mut self) {
        self.current_frame = self.current_frame.saturating_add(1);
    }

    /// Marks `layer` as used during the current frame.
    pub fn touch_layer(&mut self, layer: u32) {
        if let Some(page) = self.pages.get_mut(layer as usize) {
            page.last_used_frame = self.current_frame;
        }
    }

    #[cfg(test)]
    pub fn page_last_used_frame(&self, layer: u32) -> Option<u64> {
        self.pages.get(layer as usize).map(|p| p.last_used_frame)
    }

    #[cfg(test)]
    pub fn page_entry_count(&self, layer: u32) -> Option<usize> {
        self.pages.get(layer as usize).map(|p| p.entries.len())
    }

    /// Evicts only the least-recently-used non-active page (`last_used_frame < current_frame`).
    ///
    /// Returns `None` if every page was already touched during the current frame so mid-frame
    /// callers never lose entries uploaded earlier in the same frame.
    pub fn evict_lru_page(&mut self) -> Option<u32> {
        let current = self.current_frame;
        let victim = self
            .pages
            .iter()
            .enumerate()
            .filter(|(_, page)| page.last_used_frame < current)
            .min_by_key(|(_, page)| page.last_used_frame)
            .map(|(idx, _)| idx)?;

        let evicted_keys: Vec<GlyphKey> = self.pages[victim].entries.drain().collect();
        for key in evicted_keys {
            self.entries.remove(&key);
        }
        self.pages[victim].shelf = Shelf::default();
        self.pages[victim].last_used_frame = current;
        self.generation = next_generation();
        Some(victim as u32)
    }

    pub fn reset_for_rebuild(&mut self, device: &wgpu::Device, dimension: u32) {
        if dimension != self.dimension {
            let mut replacement =
                Self::with_dimension_and_layers(device, dimension, self.layer_count);
            replacement.generation = self.generation;
            replacement.max_dimension = self.max_dimension;
            replacement.current_frame = self.current_frame;
            replacement.upload_scratch = std::mem::take(&mut self.upload_scratch);
            #[cfg(test)]
            {
                replacement.growth_count = self.growth_count + 1;
                replacement.fail_after_insertions = self.fail_after_insertions;
            }
            *self = replacement;
        }
        self.clear();
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn get_entry(&self, text: &str, bold: bool, italic: bool) -> Option<AtlasEntry> {
        self.entries
            .get(&(text, bold, italic) as &dyn GlyphKeyView)
            .copied()
    }

    pub fn get_or_insert(
        &mut self,
        text: &str,
        bold: bool,
        italic: bool,
        is_wide: bool,
        config: &RendererConfig,
        queue: &wgpu::Queue,
    ) -> Result<Option<AtlasEntry>, NativeTerminalError> {
        if text.is_empty() || text.chars().all(char::is_whitespace) {
            return Ok(None);
        }
        if let Some(entry) = self.get_entry(text, bold, italic) {
            self.touch_layer(entry.layer);
            return Ok(Some(entry));
        }
        let key = GlyphKey {
            text: CellText::from(text),
            bold,
            italic,
        };
        self.insert_prepared(&PreparedGlyph::new(key, is_wide, config), queue)
    }

    /// Empty is successful absence; Full is typed LimitExceeded, never a missing glyph.
    pub fn insert_prepared(
        &mut self,
        glyph: &PreparedGlyph,
        queue: &wgpu::Queue,
    ) -> Result<Option<AtlasEntry>, NativeTerminalError> {
        if let Some(&entry) = self.entries.get(&glyph.key) {
            self.touch_layer(entry.layer);
            return Ok(Some(entry));
        }
        let Some(rasterized) = &glyph.raster else {
            return Ok(None);
        };
        #[cfg(test)]
        if let Some(remaining) = &mut self.fail_after_insertions {
            if *remaining == 0 {
                return Err(NativeTerminalError::LimitExceeded);
            }
            *remaining -= 1;
        }
        let (width, height) = (glyph.width, glyph.height);
        let placed = self.pages.iter_mut().enumerate().find_map(|(layer, page)| {
            page.shelf
                .place(width, height, self.dimension)
                .map(|origin| (layer as u32, origin))
        });
        let (layer, [x, y]) = match placed {
            Some(slot) => slot,
            None => {
                // Evict only the least-recently-used non-active page. If every page
                // is active in the current frame, return LimitExceeded without mutating.
                let victim = self
                    .evict_lru_page()
                    .ok_or(NativeTerminalError::LimitExceeded)?;
                let origin = self.pages[victim as usize]
                    .shelf
                    .place(width, height, self.dimension)
                    .ok_or(NativeTerminalError::LimitExceeded)?;
                (victim, origin)
            }
        };
        self.pages[layer as usize].last_used_frame = self.current_frame;
        let is_color = rasterized.is_color();
        let (texture, bytes, bytes_per_texel) = match rasterized {
            RasterizedGlyph::Alpha(alpha) => (&self.mask_texture, alpha.as_slice(), 1),
            RasterizedGlyph::Subpixel(bytes) => {
                subpixel_coverage_to_r8(bytes, &mut self.upload_scratch);
                (&self.mask_texture, self.upload_scratch.as_slice(), 1)
            }
            RasterizedGlyph::Color(bytes) => (&self.color_texture, bytes.as_slice(), 4),
        };
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: layer },
                aspect: wgpu::TextureAspect::All,
            },
            bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * bytes_per_texel),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let entry = AtlasEntry {
            uv_min: [
                x as f32 / self.dimension as f32,
                y as f32 / self.dimension as f32,
            ],
            uv_max: [
                (x + width) as f32 / self.dimension as f32,
                (y + height) as f32 / self.dimension as f32,
            ],
            width,
            height,
            layer,
            is_color,
        };
        self.pages[layer as usize].entries.insert(glyph.key.clone());
        self.entries.insert(glyph.key.clone(), entry);
        Ok(Some(entry))
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        for page in &mut self.pages {
            page.shelf = Shelf::default();
            page.entries.clear();
            page.last_used_frame = 0;
        }
        self.generation = next_generation();
    }

    pub fn stats(&self, config: &RendererConfig) -> GlyphAtlasStats {
        let pair_bytes = std::mem::size_of::<(GlyphKey, AtlasEntry)>();
        // Cast before byte arithmetic. The theoretical maximum saturates if a
        // device's bound exceeds the address space; current payload stays exact.
        let dimension = self.dimension as usize;
        let maximum = self.max_dimension as usize;
        let layers = self.layer_count as usize;
        let max_entries = (maximum / config.cell_height_px as usize)
            .saturating_mul(maximum.saturating_add(1) / (config.cell_width_px as usize + 1))
            .saturating_mul(layers);
        GlyphAtlasStats {
            entry_count: self.entries.len(),
            allocated_bytes: dimension * dimension * layers * BYTES_PER_ATLAS_TEXEL
                + self.entries.len() * pair_bytes,
            max_capacity_bytes: maximum
                .saturating_mul(maximum)
                .saturating_mul(layers)
                .saturating_mul(BYTES_PER_ATLAS_TEXEL)
                .saturating_add(max_entries.saturating_mul(pair_bytes)),
        }
    }
}

/// One atlas shared by every renderer with the same [`GlyphAtlasKey`] on one GPU device, plus
/// the bind group that samples it. Whoever recreates the textures rebuilds the bind group under
/// the same lock, so every holder always encodes against the current textures.
pub struct SharedGlyphAtlas {
    pub atlas: GlyphAtlas,
    pub bind_group: wgpu::BindGroup,
    /// Per holder, the glyphs its last frame showed (sorted, deduplicated key hashes). The
    /// atlas is sized for their union, so holders neither evict each other nor grow it for
    /// glyphs nobody shows any more.
    live_glyphs: HashMap<u64, Vec<u64>>,
}

impl SharedGlyphAtlas {
    pub fn new(device: &wgpu::Device, layout: &wgpu::BindGroupLayout) -> Self {
        let atlas = GlyphAtlas::new(device);
        let bind_group = atlas_bind_group(device, layout, &atlas);
        Self {
            atlas,
            bind_group,
            live_glyphs: HashMap::new(),
        }
    }

    fn base_dimension(&self) -> u32 {
        BASE_DIMENSION.min(self.atlas.max_dimension)
    }

    pub fn has_live_glyphs(&self, holder: u64) -> bool {
        self.live_glyphs.contains_key(&holder)
    }

    pub fn is_grown(&self) -> bool {
        self.atlas.dimension > self.base_dimension()
    }

    /// Returns `true` when the shared atlas has reached 75% of its conservative
    /// worst-case slot capacity, so live-glyph tracking engages ahead of eviction.
    pub fn is_near_capacity(&self, config: &RendererConfig) -> bool {
        let layers = self.atlas.layer_count.max(1) as usize;
        let capacity = worst_case_slots(self.atlas.dimension, config).saturating_mul(layers);
        self.atlas.entries.len().saturating_mul(4) >= capacity.saturating_mul(3)
    }

    /// Records the glyphs `holder` shows now; `fill` may push repeats.
    pub fn record_live_glyphs(
        &mut self,
        holder: u64,
        fill: impl FnOnce(&GlyphAtlas, &mut Vec<u64>),
    ) {
        let live = self.live_glyphs.entry(holder).or_default();
        live.clear();
        fill(&self.atlas, live);
        live.sort_unstable();
        live.dedup();
    }

    fn live_union(&self) -> HashSet<u64> {
        self.live_glyphs.values().flatten().copied().collect()
    }

    /// Smallest dimension from the base whose worst-case slot count across all array layers holds `glyphs`.
    fn dimension_for(&self, glyphs: usize, config: &RendererConfig) -> Option<u32> {
        let maximum = self.atlas.max_dimension;
        let layers = self.atlas.layer_count.max(1) as usize;
        let mut candidate = self.base_dimension();
        loop {
            if worst_case_slots(candidate, config).saturating_mul(layers) >= glyphs {
                return Some(candidate);
            }
            if candidate == maximum {
                return None;
            }
            candidate = candidate.saturating_mul(2).min(maximum);
        }
    }

    /// Dimension for the one rebuild after `holder`'s frame overflowed the atlas.
    ///
    /// The frame's own glyphs always fit. The atlas grows past that only when the union of
    /// every holder's live glyphs does not fit, so an overflow caused by glyphs no pane shows
    /// any more clears the atlas at its size (or a smaller one) instead of growing it.
    pub fn rebuild_dimension(
        &mut self,
        holder: u64,
        prepared: &PreparedGlyphs,
        config: &RendererConfig,
    ) -> Result<u32, NativeTerminalError> {
        let own = prepared.fitting_dimension(
            self.base_dimension(),
            self.atlas.max_dimension,
            self.atlas.layer_count,
        )?;
        self.record_live_glyphs(holder, |_, live| live.extend(prepared.slot_hashes()));
        let union = self.live_union().len();
        if union == self.live_glyphs[&holder].len() {
            return Ok(own);
        }
        // A union no atlas can hold leaves the holders evicting each other at the frame's size.
        Ok(self
            .dimension_for(union, config)
            .map_or(own, |shared| shared.max(own)))
    }

    /// Forgets a holder that dropped or moved to another atlas, and shrinks the atlas when
    /// every remaining holder's live glyphs fit a smaller one.
    pub fn release_holder(
        &mut self,
        holder: u64,
        remaining_holders: usize,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        config: &RendererConfig,
    ) {
        self.live_glyphs.remove(&holder);
        // A holder without a record could need more than the others show.
        if remaining_holders == 0
            || self.live_glyphs.len() < remaining_holders
            || self.atlas.dimension <= self.base_dimension()
        {
            return;
        }
        if let Some(dimension) = self.dimension_for(self.live_union().len(), config) {
            if dimension < self.atlas.dimension {
                self.reset_for_rebuild(device, layout, dimension);
            }
        }
    }

    pub fn reset_for_rebuild(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        dimension: u32,
    ) {
        let resized = dimension != self.atlas.dimension;
        self.atlas.reset_for_rebuild(device, dimension);
        if resized {
            self.bind_group = atlas_bind_group(device, layout, &self.atlas);
        }
    }
    #[cfg(test)]
    pub fn reset_layers_for_test(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        dimension: u32,
        layer_count: u32,
    ) {
        self.atlas
            .reset_layers_for_test(device, dimension, layer_count);
        self.bind_group = atlas_bind_group(device, layout, &self.atlas);
        self.live_glyphs.clear();
    }
}

fn atlas_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    atlas: &GlyphAtlas,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("Atlas Bind Group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&atlas.mask_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&atlas.color_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(&atlas.sampler),
            },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::gpu_context::GpuContext;
    use crate::renderer::types::RendererTheme;

    #[test]
    fn test_atlas_color_and_mask_coexist() {
        let gpu = match GpuContext::new() {
            Ok(gpu) => gpu,
            Err(error) => {
                eprintln!("FERRYX_GPU_TEST_UNAVAILABLE: {error}");
                return;
            }
        };
        eprintln!("FERRYX_GPU_TEST_READY");

        let mut atlas = GlyphAtlas::new(&gpu.device);
        let config = RendererConfig {
            cell_width_px: 10,
            cell_height_px: 20,
            device_scale_factor: 1.0,
            theme: RendererTheme::default(),
        };

        let mask_entry = atlas
            .get_or_insert("A", false, false, false, &config, &gpu.queue)
            .unwrap()
            .expect("must insert 'A'");
        assert!(
            !mask_entry.is_color,
            "'A' should be a mask entry (not color)"
        );

        #[cfg(target_os = "macos")]
        {
            let color_entry = atlas
                .get_or_insert("😺", false, false, true, &config, &gpu.queue)
                .unwrap()
                .expect("must insert '😺'");
            assert!(color_entry.is_color, "'😺' should be a color entry");

            let stats = atlas.stats(&config);
            assert_eq!(stats.entry_count, 2, "both mask and color entries coexist");

            let queried_mask = atlas.get_entry("A", false, false).expect("find 'A'");
            assert!(!queried_mask.is_color);

            let queried_color = atlas.get_entry("😺", false, false).expect("find '😺'");
            assert!(queried_color.is_color);
        }
    }

    #[test]
    fn atlas_overflow_never_invalidates_earlier_entries_mid_frame() {
        let gpu = match GpuContext::new() {
            Ok(g) => g,
            Err(error) => {
                eprintln!("FERRYX_GPU_TEST_UNAVAILABLE: {error}");
                return;
            }
        };
        eprintln!("FERRYX_GPU_TEST_READY");
        let mut atlas = GlyphAtlas::new(&gpu.device);
        let config = RendererConfig {
            cell_width_px: 16,
            cell_height_px: 32,
            device_scale_factor: 2.0,
            theme: RendererTheme::default(),
        };
        let first = atlas
            .get_or_insert("a0", false, false, false, &config, &gpu.queue)
            .unwrap()
            .expect("first insert must succeed");
        let generation_after_first = atlas.generation;

        // Insert unique narrow glyphs far beyond 4-page capacity (1024/16 * 1024/32 * 4 ~= 8k).
        // Stop on LimitExceeded (all pages touched in the current frame => no mid-frame eviction).
        let mut saw_overflow = false;
        for i in 1..20_000u32 {
            if atlas
                .get_or_insert(&format!("a{i}"), false, false, false, &config, &gpu.queue)
                .is_err()
            {
                saw_overflow = true;
                break;
            }
        }
        assert!(
            saw_overflow,
            "unique 16x32 slots must exceed the 4-page atlas budget within a single frame"
        );
        assert_eq!(
            atlas.generation, generation_after_first,
            "overflow must NOT bump generation mid-frame"
        );
        assert_eq!(
            atlas.get_entry("a0", false, false),
            Some(first),
            "overflow must NOT evict entries inserted earlier in the frame"
        );

        // After a between-frame clear, fresh inserts must succeed again.
        atlas.clear();
        assert!(
            atlas
                .get_or_insert("a0", false, false, false, &config, &gpu.queue)
                .unwrap()
                .is_some(),
            "insert after clear must succeed"
        );
    }

    #[test]
    fn atlas_skips_all_zero_raster_without_allocating_slot() {
        let gpu = match GpuContext::new() {
            Ok(g) => g,
            Err(error) => {
                eprintln!("FERRYX_GPU_TEST_UNAVAILABLE: {error}");
                return;
            }
        };
        eprintln!("FERRYX_GPU_TEST_READY");
        let mut atlas = GlyphAtlas::new(&gpu.device);
        let config = RendererConfig {
            cell_width_px: 16,
            cell_height_px: 32,
            device_scale_factor: 2.0,
            theme: RendererTheme::default(),
        };
        let before = atlas.stats(&config).entry_count;
        let result = atlas.get_or_insert("\u{10FFFD}", false, false, false, &config, &gpu.queue);
        assert!(
            result.unwrap().is_none(),
            "all-zero raster must return None"
        );
        assert_eq!(
            atlas.stats(&config).entry_count,
            before,
            "all-zero raster must not allocate an atlas slot"
        );
    }

    #[test]
    fn subpixel_coverage_to_r8_keeps_alpha_and_reuses_scratch_buffer() {
        let mut scratch = Vec::new();
        subpixel_coverage_to_r8(
            &[1, 2, 3, 0, 9, 9, 9, 64, 0, 0, 0, 128, 7, 7, 7, 255],
            &mut scratch,
        );
        assert_eq!(scratch, vec![0, 64, 128, 255]);
        let ptr_after_first = scratch.as_ptr();
        let cap_after_first = scratch.capacity();

        subpixel_coverage_to_r8(&[5, 5, 5, 10, 6, 6, 6, 20], &mut scratch);
        assert_eq!(scratch, vec![10, 20]);
        assert_eq!(
            scratch.as_ptr(),
            ptr_after_first,
            "smaller upload must reuse scratch buffer allocation"
        );
        assert_eq!(scratch.capacity(), cap_after_first);
    }

    #[test]
    fn glyph_key_cell_text_borrowed_lookup_matches_inline_and_heap() {
        let long_cluster = "e\u{0301}".repeat(10); // 30 UTF-8 bytes -> Heap
        let mut map = HashMap::new();
        map.insert(
            GlyphKey {
                text: CellText::from("東"),
                bold: true,
                italic: false,
            },
            1usize,
        );
        map.insert(
            GlyphKey {
                text: CellText::from(long_cluster.as_str()),
                bold: false,
                italic: true,
            },
            2usize,
        );

        assert_eq!(map.get(&("東", true, false) as &dyn GlyphKeyView), Some(&1));
        assert_eq!(
            map.get(&(long_cluster.as_str(), false, true) as &dyn GlyphKeyView),
            Some(&2)
        );
        assert_eq!(map.get(&("東", false, false) as &dyn GlyphKeyView), None);
    }

    #[test]
    fn effective_layer_count_clamps_and_falls_back_to_one_page() {
        assert_eq!(effective_layer_count(0), 1);
        assert_eq!(effective_layer_count(1), 1);
        assert_eq!(effective_layer_count(2), 2);
        assert_eq!(effective_layer_count(4), 4);
        assert_eq!(effective_layer_count(256), ATLAS_MAX_PAGES);
    }

    #[test]
    fn d2array_lru_evicts_only_cold_page_and_preserves_hot_pages() {
        let gpu = match GpuContext::new() {
            Ok(g) => g,
            Err(error) => {
                eprintln!("FERRYX_GPU_TEST_UNAVAILABLE: {error}");
                return;
            }
        };
        eprintln!("FERRYX_GPU_TEST_READY");

        // Small 32x32 dimension with 16x16 glyphs => 1 glyph per page (width 16 + 1px pad = 17,
        // next glyph wraps to y=16, height 16 fits -> 2 glyphs/page; 4 pages => 8 glyphs max).
        let _config = RendererConfig {
            cell_width_px: 16,
            cell_height_px: 16,
            device_scale_factor: 1.0,
            theme: RendererTheme::default(),
        };
        let mut atlas = GlyphAtlas::new_with_layers(&gpu.device, 32, ATLAS_MAX_PAGES);
        assert_eq!(atlas.layer_count, ATLAS_MAX_PAGES);

        // Frame 1: fill all 4 pages completely using synthetic non-empty keys.
        let mut page_keys: [Vec<GlyphKey>; 4] = Default::default();
        let make_glyph = |label: &str| PreparedGlyph {
            key: GlyphKey {
                text: CellText::from(label),
                bold: false,
                italic: false,
            },
            width: 16,
            height: 16,
            raster: Some(RasterizedGlyph::Alpha(vec![255; 16 * 16])),
        };

        for idx in 0..8usize {
            let g = make_glyph(&format!("g{idx}"));
            let entry = atlas
                .insert_prepared(&g, &gpu.queue)
                .expect("fill page")
                .expect("entry present");
            page_keys[entry.layer as usize].push(g.key);
        }
        assert!(
            page_keys.iter().all(|k| !k.is_empty()),
            "all 4 pages should be populated"
        );
        // Confirm atlas is completely full within frame 1 (cannot evict active pages).
        assert!(matches!(
            atlas.insert_prepared(&make_glyph("overflow_same_frame"), &gpu.queue),
            Err(NativeTerminalError::LimitExceeded)
        ));

        // Frame 2: touch pages 0, 2, and 3, leaving page 1 cold.
        atlas.begin_frame();
        atlas.touch_layer(0);
        atlas.touch_layer(2);
        atlas.touch_layer(3);
        let gen_before_evict = atlas.generation;

        // Inserting a new glyph in Frame 2 must evict ONLY page 1.
        let new_glyph = make_glyph("new_hot");
        let new_entry = atlas
            .insert_prepared(&new_glyph, &gpu.queue)
            .expect("evict cold page 1")
            .expect("new entry present");
        assert_eq!(new_entry.layer, 1, "only cold page 1 must be evicted");
        assert_ne!(
            atlas.generation, gen_before_evict,
            "eviction must bump generation so row cache drops stale references"
        );

        // Page 1's prior glyphs are gone; pages 0, 2, and 3 remain cached.
        for key in &page_keys[1] {
            assert!(
                atlas
                    .get_entry(key.text.as_str(), key.bold, key.italic)
                    .is_none(),
                "evicted page 1 glyph {} must be removed",
                key.text
            );
        }
        for hot_layer in [0usize, 2, 3] {
            for key in &page_keys[hot_layer] {
                assert!(
                    atlas
                        .get_entry(key.text.as_str(), key.bold, key.italic)
                        .is_some(),
                    "hot page {hot_layer} glyph {} must remain cached",
                    key.text
                );
            }
        }
    }
}
