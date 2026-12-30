//! Row-level dirty cache tracking and incremental instance reuse.

use super::atlas::{GlyphAtlas, PreparedGlyphs};
use super::instances::{build_row_instances_impl, compute_row_hash, RowCacheEntry};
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
}

impl RowCacheManager {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            last_atlas_generation: 0,
            live_glyphs_changed: false,
            scratch_bg: Vec::new(),
            scratch_glyph: Vec::new(),
        }
    }

    pub fn bg_instances(&self) -> &[RectInstance] {
        &self.scratch_bg
    }

    pub fn glyph_instances(&self) -> &[GlyphInstance] {
        &self.scratch_glyph
    }

    pub fn glyph_instances_mut(&mut self) -> &mut [GlyphInstance] {
        &mut self.scratch_glyph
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
            self.live_glyphs_changed = true;
        }

        if self.entries.len() != snapshot.rows as usize {
            self.entries = vec![RowCacheEntry::default(); snapshot.rows as usize];
            self.live_glyphs_changed = true;
        }

        let mut rebuilt: u16 = 0;
        let mut reused: u16 = 0;

        for row in 0..snapshot.rows {
            let row_hash = compute_row_hash(row, snapshot, selection, config);
            let cached = &self.entries[row as usize];

            if cached.hash == row_hash && !cached.bg_instances.is_empty() {
                for inst in &cached.glyph_instances {
                    atlas.touch_layer(inst.atlas_layer as u32);
                }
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
                        self.live_glyphs_changed = true;
                        return Err(error);
                    }
                };
                glyph_hashes.sort_unstable();
                glyph_hashes.dedup();
                if glyph_hashes != self.entries[row as usize].glyph_hashes {
                    self.live_glyphs_changed = true;
                }
                self.entries[row as usize] = RowCacheEntry {
                    hash: row_hash,
                    bg_instances: bg,
                    glyph_instances: glyph,
                    glyph_hashes,
                };
                rebuilt += 1;
            }
        }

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

        Ok((rebuilt, reused))
    }
}
