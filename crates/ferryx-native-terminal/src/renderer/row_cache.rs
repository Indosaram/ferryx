//! Row-level dirty cache tracking and incremental instance reuse.

use std::sync::Arc;

use super::atlas::{GlyphAtlas, PreparedGlyphs};
use super::instances::{
    build_row_instances_impl, compute_row_hash, compute_row_meta_hash, RowCacheEntry,
};
use super::pipeline::{GlyphInstance, RectInstance};
use super::types::{RendererConfig, SelectionSnapshot};
use crate::error::NativeTerminalError;
use crate::snapshot::RenderSnapshot;

#[derive(Default)]
pub struct RowCacheManager {
    entries: Vec<RowCacheEntry>,
    last_atlas_generation: u64,
    live_glyphs_changed: bool,
    scratch_bg: Vec<RectInstance>,
    scratch_glyph: Vec<GlyphInstance>,
    flattened_valid: bool,
    version: u64,
    #[cfg(test)]
    pub(crate) ptr_fast_path_hits: usize,
    #[cfg(test)]
    pub(crate) flatten_count: usize,
}

#[inline]
fn compute_layer_mask(glyphs: &[GlyphInstance]) -> (u64, bool) {
    let mut mask = 0u64;
    let mut overflow = false;
    for inst in glyphs {
        let layer = inst.atlas_layer as u32;
        if layer < 64 {
            mask |= 1u64 << layer;
        } else {
            overflow = true;
        }
    }
    (mask, overflow)
}

#[inline]
fn touch_entry_layers(entry: &RowCacheEntry, atlas: &mut GlyphAtlas) {
    let mut mask = entry.atlas_layer_mask;
    while mask != 0 {
        let layer = mask.trailing_zeros();
        atlas.touch_layer(layer);
        mask &= mask - 1;
    }
    if entry.atlas_layer_overflow {
        for inst in &entry.glyph_instances {
            let layer = inst.atlas_layer as u32;
            if layer >= 64 {
                atlas.touch_layer(layer);
            }
        }
    }
}

impl RowCacheManager {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            last_atlas_generation: 0,
            live_glyphs_changed: false,
            scratch_bg: Vec::new(),
            scratch_glyph: Vec::new(),
            flattened_valid: false,
            version: 0,
            #[cfg(test)]
            ptr_fast_path_hits: 0,
            #[cfg(test)]
            flatten_count: 0,
        }
    }

    pub fn bg_instances(&self) -> &[RectInstance] {
        &self.scratch_bg
    }

    pub fn glyph_instances(&self) -> &[GlyphInstance] {
        &self.scratch_glyph
    }

    /// Monotonically incremented whenever the flattened instance buffers change.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// True if the last `update_and_flatten` call changed the set of resident glyph hashes
    /// across any visible row (or reset the row cache after resize / atlas generation change).
    pub fn live_glyphs_changed(&self) -> bool {
        self.live_glyphs_changed
    }

    /// Yields precomputed, per-row deduplicated atlas key hashes for every visible row.
    /// Zero SipHash or HashMap lookups are performed here.
    pub fn live_glyph_hashes(&self) -> impl Iterator<Item = u64> + '_ {
        self.entries
            .iter()
            .flat_map(|entry| entry.glyph_hashes.iter().copied())
    }

    pub fn update_and_flatten(
        &mut self,
        snapshot: &RenderSnapshot,
        selection: Option<&SelectionSnapshot>,
        config: &RendererConfig,
        atlas: &mut GlyphAtlas,
        queue: &wgpu::Queue,
        prepared: Option<&PreparedGlyphs>,
    ) -> Result<(u16, u16), NativeTerminalError> {
        self.live_glyphs_changed = false;

        if atlas.generation != self.last_atlas_generation {
            self.entries.clear();
            self.last_atlas_generation = atlas.generation;
            self.flattened_valid = false;
            self.live_glyphs_changed = true;
        }

        if self.entries.len() != snapshot.rows as usize {
            self.entries = vec![RowCacheEntry::default(); snapshot.rows as usize];
            self.flattened_valid = false;
            self.live_glyphs_changed = true;
        }

        let mut rebuilt: u16 = 0;
        let mut reused: u16 = 0;

        for row in 0..snapshot.rows {
            let row_idx = row as usize;
            let row_arc = snapshot.grid.get(row_idx);
            let meta_hash = compute_row_meta_hash(row, snapshot, selection, config);

            // O(1) fast path: when the row's Arc allocation identity and non-cell
            // row metadata (config, cols, cursor, selection) are both unchanged,
            // skip hashing every cell in the row.
            let same_arc = {
                let cached = &self.entries[row_idx];
                cached.row_meta_hash == meta_hash
                    && !cached.bg_instances.is_empty()
                    && cached
                        .row_arc
                        .as_ref()
                        .zip(row_arc)
                        .is_some_and(|(weak, arc)| {
                            weak.strong_count() > 0 && std::ptr::eq(weak.as_ptr(), Arc::as_ptr(arc))
                        })
            };

            if same_arc {
                touch_entry_layers(&self.entries[row_idx], atlas);
                #[cfg(test)]
                {
                    self.ptr_fast_path_hits += 1;
                }
                reused += 1;
                continue;
            }

            let row_hash = compute_row_hash(row, snapshot, selection, config);
            let content_hit = {
                let cached = &self.entries[row_idx];
                cached.hash == row_hash && !cached.bg_instances.is_empty()
            };

            if content_hit {
                let cached = &mut self.entries[row_idx];
                cached.row_arc = row_arc.map(Arc::downgrade);
                cached.row_meta_hash = meta_hash;
                touch_entry_layers(cached, atlas);
                reused += 1;
            } else {
                let mut glyph_hashes = Vec::new();
                let (bg, glyph) = match build_row_instances_impl(
                    row,
                    snapshot,
                    selection,
                    config,
                    atlas,
                    queue,
                    prepared,
                    Some(&mut glyph_hashes),
                ) {
                    Ok(instances) => instances,
                    Err(error) => {
                        // Earlier rows in this attempt may already have been cached.
                        self.entries.clear();
                        self.flattened_valid = false;
                        self.live_glyphs_changed = true;
                        return Err(error);
                    }
                };
                let (atlas_layer_mask, atlas_layer_overflow) = compute_layer_mask(&glyph);
                glyph_hashes.sort_unstable();
                glyph_hashes.dedup();
                if glyph_hashes != self.entries[row_idx].glyph_hashes {
                    self.live_glyphs_changed = true;
                }
                self.entries[row_idx] = RowCacheEntry {
                    hash: row_hash,
                    row_arc: row_arc.map(Arc::downgrade),
                    row_meta_hash: meta_hash,
                    atlas_layer_mask,
                    atlas_layer_overflow,
                    bg_instances: bg,
                    glyph_instances: glyph,
                    glyph_hashes,
                };
                rebuilt += 1;
            }
        }

        if rebuilt > 0 || !self.flattened_valid {
            let total_bg: usize = self.entries.iter().map(|e| e.bg_instances.len()).sum();
            let total_glyph: usize = self.entries.iter().map(|e| e.glyph_instances.len()).sum();
            self.scratch_bg.clear();
            self.scratch_bg.reserve(total_bg);
            self.scratch_glyph.clear();
            self.scratch_glyph.reserve(total_glyph);
            for entry in &self.entries {
                self.scratch_bg.extend_from_slice(&entry.bg_instances);
                self.scratch_glyph.extend_from_slice(&entry.glyph_instances);
            }
            self.flattened_valid = true;
            self.version = self.version.wrapping_add(1);
            #[cfg(test)]
            {
                self.flatten_count += 1;
            }
        }

        Ok((rebuilt, reused))
    }
}
