//! Ferryx Native Terminal WGPU Renderer Implementation.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use wgpu::util::DeviceExt;

use super::atlas::{GlyphAtlasKey, SharedGlyphAtlas};
use super::gpu_context::GpuContext;
use super::images::{image_background_occluders, ImageTextures};
use super::instances::prepare_visible_glyphs;
use super::pass::{
    encode_terminal_passes_with_surface_options, FrameVertexBuffers, TerminalPassOptions,
    TerminalPassResources, TerminalPassTarget,
};
use super::pipeline::{GlyphInstance, RectInstance, RenderPipelines, ScreenUniform};
use super::render_target::{RenderTarget, TARGET_FORMAT};
use super::row_cache::RowCacheManager;
use super::types::{GlyphAtlasStats, OffscreenFrame, RendererConfig, SelectionSnapshot};
use crate::composition::PhysicalBounds;
use crate::error::NativeTerminalError;
use crate::scroll::{
    compute_attention_frame_rects, compute_scrollbar_overlay_rect, ScrollbarOverlayState,
    ATTENTION_FRAME_THICKNESS_LOGICAL_PX,
};
use crate::snapshot::RenderSnapshot;

pub struct SurfaceViewportOptions<'a> {
    pub view: &'a wgpu::TextureView,
    pub width: u32,
    pub height: u32,
    pub format: wgpu::TextureFormat,
    pub viewport: PhysicalBounds,
    pub scrollbar_overlay: Option<&'a ScrollbarOverlayState>,
    pub attention_frame: bool,
}

pub struct OffscreenViewportOptions<'a> {
    pub width: u32,
    pub height: u32,
    pub viewport: PhysicalBounds,
    pub scrollbar_overlay: Option<&'a ScrollbarOverlayState>,
    pub attention_frame: bool,
}

pub struct NativeTerminalRenderer {
    config: RendererConfig,
    pipelines: Arc<RenderPipelines>,
    // Shared with every renderer on this device that rasterizes the same font configuration.
    atlas: Arc<Mutex<SharedGlyphAtlas>>,
    atlas_key: GlyphAtlasKey,
    /// Identifies this renderer's live glyphs in the shared atlas.
    atlas_holder: u64,
    /// Atlas generation for which this renderer last recorded its live glyph set.
    atlas_live_recorded_generation: Option<u64>,
    target: Option<RenderTarget>,
    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    row_cache: RowCacheManager,
    image_textures: ImageTextures,
    vertex_buffers: FrameVertexBuffers,
    viewport_bg_scratch: Vec<RectInstance>,
    viewport_glyph_scratch: Vec<GlyphInstance>,
    last_bg_key: Option<(u64, Option<(PhysicalBounds, [u32; 4])>)>,
    last_glyph_key: Option<(u64, u32, u32)>,
    bg_upload_version: u64,
    glyph_upload_version: u64,
    overlay_scratch: Vec<RectInstance>,
    #[cfg(test)]
    preparation_attempts: usize,
    #[cfg(test)]
    fail_rebuild_after: Option<usize>,
    #[cfg(test)]
    live_glyph_record_count: usize,
    // Keep the instance owner alive until all renderer GPU resources have dropped.
    gpu: GpuContext,
}

impl NativeTerminalRenderer {
    pub fn new(config: RendererConfig) -> Result<Self, NativeTerminalError> {
        config.validate()?;

        let gpu = GpuContext::new()?;
        Self::with_gpu(config, gpu)
    }

    pub fn with_shared_surface_gpu(config: RendererConfig) -> Result<Self, NativeTerminalError> {
        config.validate()?;
        Self::with_gpu(config, GpuContext::shared_surface_context()?)
    }

    fn with_gpu(config: RendererConfig, gpu: GpuContext) -> Result<Self, NativeTerminalError> {
        static NEXT_ATLAS_HOLDER: AtomicU64 = AtomicU64::new(1);
        let pipelines = gpu.render_pipelines();
        let atlas_key = GlyphAtlasKey::for_config(&config);
        let atlas = gpu.shared_glyph_atlas(atlas_key.clone());

        let uniform_buffer = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Screen Uniform Buffer"),
                contents: bytemuck::bytes_of(&ScreenUniform {
                    screen_size: [1.0, 1.0],
                    _pad: [0.0, 0.0],
                }),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });

        let uniform_bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Uniform Bind Group"),
            layout: &pipelines.uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        Ok(Self {
            config,
            gpu,
            pipelines,
            atlas,
            atlas_key,
            atlas_holder: NEXT_ATLAS_HOLDER.fetch_add(1, Ordering::Relaxed),
            atlas_live_recorded_generation: None,
            target: None,
            uniform_buffer,
            uniform_bind_group,
            row_cache: RowCacheManager::new(),
            image_textures: ImageTextures::default(),
            vertex_buffers: FrameVertexBuffers::default(),
            viewport_bg_scratch: Vec::new(),
            viewport_glyph_scratch: Vec::new(),
            last_bg_key: None,
            last_glyph_key: None,
            bg_upload_version: 0,
            glyph_upload_version: 0,
            overlay_scratch: Vec::new(),
            #[cfg(test)]
            preparation_attempts: 0,
            #[cfg(test)]
            fail_rebuild_after: None,
            #[cfg(test)]
            live_glyph_record_count: 0,
        })
    }

    /// Returns a lock handle on the shared atlas and whether another renderer also holds it.
    ///
    /// A frame keeps the lock from glyph insertion until its submit, so no other renderer can
    /// clear or overwrite atlas slots between this frame's uploads and its draw.
    fn atlas_handle(&self) -> (Arc<Mutex<SharedGlyphAtlas>>, bool) {
        let shared = Arc::strong_count(&self.atlas) > 1;
        (Arc::clone(&self.atlas), shared)
    }

    /// No caller may encode or submit until this returns a complete set of rows.
    fn prepare_frame_instances(
        &mut self,
        atlas: &mut SharedGlyphAtlas,
        atlas_is_shared: bool,
        snapshot: &RenderSnapshot,
        selection: Option<&SelectionSnapshot>,
    ) -> Result<(u16, u16), NativeTerminalError> {
        #[cfg(test)]
        {
            self.preparation_attempts = 1;
        }
        let entries_before = atlas.atlas.entry_count();
        let generation_before = atlas.atlas.generation;
        atlas.atlas.begin_frame();
        match self.row_cache.update_and_flatten(
            snapshot,
            selection,
            &self.config,
            &mut atlas.atlas,
            &self.gpu.queue,
            None,
        ) {
            Ok((rebuilt, reused)) => {
                // Only update the shared atlas's live-glyph record when this holder has not
                // recorded for the current atlas generation, or when this frame actually changed
                // the pane's visible glyph set under atlas pressure/growth/insertions. Clean-glyph
                // frames and steady-state dirty frames reusing cached glyphs do zero lock work here.
                if atlas_is_shared {
                    let generation = atlas.atlas.generation;
                    if self.atlas_live_recorded_generation != Some(generation)
                        || !atlas.has_live_glyphs(self.atlas_holder)
                        || (rebuilt > 0
                            && self.row_cache.live_glyphs_changed()
                            && (atlas.atlas.entry_count() != entries_before
                                || generation != generation_before
                                || atlas.is_grown()
                                || atlas.is_near_capacity(&self.config)))
                    {
                        atlas.record_live_glyphs(self.atlas_holder, |_atlas, live| {
                            live.extend(self.row_cache.live_glyph_hashes());
                        });
                        self.atlas_live_recorded_generation = Some(generation);
                        #[cfg(test)]
                        {
                            self.live_glyph_record_count += 1;
                        }
                    }
                } else {
                    self.atlas_live_recorded_generation = None;
                }
                return Ok((rebuilt, reused));
            }
            Err(NativeTerminalError::LimitExceeded) => {}
            Err(error) => return Err(error),
        }

        // Only pressure pays for a row-major first-occurrence raster sequence.
        // Fit and the one permitted rebuild use the SAME dimensions and empties.
        let prepared = prepare_visible_glyphs(snapshot, &self.config);
        let dimension = atlas.rebuild_dimension(self.atlas_holder, &prepared, &self.config)?;
        atlas.reset_for_rebuild(&self.gpu.device, &self.pipelines.atlas_layout, dimension);
        #[cfg(test)]
        {
            self.preparation_attempts = 2;
            atlas.atlas.fail_after_insertions = self.fail_rebuild_after;
        }
        // The row cache invalidates ALL partial rows on every error. In particular,
        // a second Full remains LimitExceeded: no encode, partial success or third try.
        self.row_cache.update_and_flatten(
            snapshot,
            selection,
            &self.config,
            &mut atlas.atlas,
            &self.gpu.queue,
            Some(&prepared),
        )
    }

    /// Returns a reference to the active renderer configuration.
    pub fn config(&self) -> &RendererConfig {
        &self.config
    }

    /// Safely updates renderer configuration; a new font configuration moves to its own atlas.
    pub fn update_config(&mut self, config: RendererConfig) -> Result<(), NativeTerminalError> {
        config.validate()?;
        if self.config != config {
            let geometry_changed = self.config.cell_width_px != config.cell_width_px
                || self.config.cell_height_px != config.cell_height_px
                || self.config.device_scale_factor != config.device_scale_factor;
            self.config = config;
            let atlas_key = GlyphAtlasKey::for_config(&self.config);
            if atlas_key != self.atlas_key {
                self.release_atlas();
                // Atlas generations are process-unique, so the row cache rebuilds every row.
                self.atlas = self.gpu.shared_glyph_atlas(atlas_key.clone());
                self.atlas_key = atlas_key;
                self.atlas_live_recorded_generation = None;
            }
            if geometry_changed {
                self.target = None;
            }
        }
        Ok(())
    }

    /// Provides access to the underlying WGPU adapter metadata.
    pub fn adapter_info(&self) -> &wgpu::AdapterInfo {
        &self.gpu.adapter_info
    }

    /// Creates a native render surface using the renderer's WGPU instance.
    pub fn create_surface<'a>(
        &self,
        target: impl Into<wgpu::SurfaceTarget<'a>>,
    ) -> Result<wgpu::Surface<'a>, NativeTerminalError> {
        self.gpu.create_surface(target)
    }

    /// Configures a native surface with matching device capabilities and returns its format.
    pub fn configure_surface(
        &self,
        surface: &wgpu::Surface,
        width: u32,
        height: u32,
    ) -> Result<wgpu::TextureFormat, NativeTerminalError> {
        self.gpu.configure_surface(surface, width, height)
    }

    /// Presents a surface texture using the GPU queue.
    pub fn present(&self, frame: wgpu::SurfaceTexture) {
        self.gpu.queue.present(frame);
    }

    pub fn render_snapshot(
        &mut self,
        snapshot: &RenderSnapshot,
        selection: Option<&SelectionSnapshot>,
    ) -> Result<OffscreenFrame, NativeTerminalError> {
        let (width_px, height_px) = self.validate_and_dims(snapshot)?;
        let errors = self.gpu.error_scope();
        let (atlas_handle, atlas_is_shared) = self.atlas_handle();
        let mut atlas = atlas_handle.lock();
        let (rebuilt, reused) =
            self.prepare_frame_instances(&mut atlas, atlas_is_shared, snapshot, selection)?;
        let images = self.image_textures.prepare(
            &self.gpu.device,
            &self.gpu.queue,
            &self.pipelines,
            snapshot,
            &self.config,
            [0.0; 2],
        )?;
        let occluders = image_background_occluders(
            snapshot,
            &self.config,
            selection,
            self.row_cache.bg_instances(),
        );

        if self
            .target
            .as_ref()
            .is_none_or(|t| t.width != width_px || t.height != height_px)
        {
            self.target = Some(RenderTarget::new(&self.gpu.device, width_px, height_px));
        }
        let target = self
            .target
            .as_ref()
            .ok_or_else(|| NativeTerminalError::GpuBufferError("Target missing".into()))?;

        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Offscreen Encoder"),
            });

        let clear_color = wgpu::Color {
            r: self.config.theme.background[0] as f64,
            g: self.config.theme.background[1] as f64,
            b: self.config.theme.background[2] as f64,
            a: self.config.theme.background[3] as f64,
        };

        let cache_version = self.row_cache.version();
        let bg_key = (cache_version, None);
        if self.last_bg_key != Some(bg_key) {
            self.bg_upload_version = self.bg_upload_version.wrapping_add(1);
            self.last_bg_key = Some(bg_key);
        }
        let glyph_key = (cache_version, 0, 0);
        if self.last_glyph_key != Some(glyph_key) {
            self.glyph_upload_version = self.glyph_upload_version.wrapping_add(1);
            self.last_glyph_key = Some(glyph_key);
        }

        encode_terminal_passes_with_surface_options(
            TerminalPassResources {
                device: &self.gpu.device,
                queue: &self.gpu.queue,
                pipelines: &self.pipelines,
                uniform_buf: &self.uniform_buffer,
                uniform_bg: &self.uniform_bind_group,
                atlas_bg: &atlas.bind_group,
            },
            &mut encoder,
            TerminalPassTarget {
                view: &target.view,
                format: TARGET_FORMAT,
                width: width_px,
                height: height_px,
            },
            self.row_cache.bg_instances(),
            self.row_cache.glyph_instances(),
            &mut self.vertex_buffers,
            TerminalPassOptions {
                clear_color,
                scissor: None,
                overlay: &[],
                images: &images,
                image_occluders: &occluders,
                bg_version: Some(self.bg_upload_version),
                glyph_version: Some(self.glyph_upload_version),
            },
        );
        target.copy_to_staging(&mut encoder);
        self.gpu.queue.submit(Some(encoder.finish()));
        drop(atlas);

        errors.finish()?;
        let errors = self.gpu.error_scope();
        let mut frame = target.readback_frame(&self.gpu.device, snapshot.rows)?;
        errors.finish()?;

        frame.rebuilt_row_count = rebuilt;
        frame.reused_row_count = reused;
        Ok(frame)
    }

    /// Renders snapshot passes directly into an external GPU TextureView (e.g. swapchain surface).
    pub fn render_to_surface_view(
        &mut self,
        snapshot: &RenderSnapshot,
        selection: Option<&SelectionSnapshot>,
        view: &wgpu::TextureView,
        width_px: u32,
        height_px: u32,
        format: wgpu::TextureFormat,
    ) -> Result<(u16, u16), NativeTerminalError> {
        let (_, _) = self.validate_and_dims(snapshot)?;
        let errors = self.gpu.error_scope();
        let (atlas_handle, atlas_is_shared) = self.atlas_handle();
        let mut atlas = atlas_handle.lock();
        let (rebuilt, reused) =
            self.prepare_frame_instances(&mut atlas, atlas_is_shared, snapshot, selection)?;
        let images = self.image_textures.prepare(
            &self.gpu.device,
            &self.gpu.queue,
            &self.pipelines,
            snapshot,
            &self.config,
            [0.0; 2],
        )?;
        let occluders = image_background_occluders(
            snapshot,
            &self.config,
            selection,
            self.row_cache.bg_instances(),
        );

        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Surface Encoder"),
            });

        let clear_color = wgpu::Color {
            r: self.config.theme.background[0] as f64,
            g: self.config.theme.background[1] as f64,
            b: self.config.theme.background[2] as f64,
            a: self.config.theme.background[3] as f64,
        };

        let cache_version = self.row_cache.version();
        let bg_key = (cache_version, None);
        if self.last_bg_key != Some(bg_key) {
            self.bg_upload_version = self.bg_upload_version.wrapping_add(1);
            self.last_bg_key = Some(bg_key);
        }
        let glyph_key = (cache_version, 0, 0);
        if self.last_glyph_key != Some(glyph_key) {
            self.glyph_upload_version = self.glyph_upload_version.wrapping_add(1);
            self.last_glyph_key = Some(glyph_key);
        }

        encode_terminal_passes_with_surface_options(
            TerminalPassResources {
                device: &self.gpu.device,
                queue: &self.gpu.queue,
                pipelines: &self.pipelines,
                uniform_buf: &self.uniform_buffer,
                uniform_bg: &self.uniform_bind_group,
                atlas_bg: &atlas.bind_group,
            },
            &mut encoder,
            TerminalPassTarget {
                view,
                format,
                width: width_px,
                height: height_px,
            },
            self.row_cache.bg_instances(),
            self.row_cache.glyph_instances(),
            &mut self.vertex_buffers,
            TerminalPassOptions {
                clear_color,
                scissor: None,
                overlay: &[],
                images: &images,
                image_occluders: &occluders,
                bg_version: Some(self.bg_upload_version),
                glyph_version: Some(self.glyph_upload_version),
            },
        );
        self.gpu.queue.submit(Some(encoder.finish()));
        errors.finish()?;

        Ok((rebuilt, reused))
    }

    pub fn render_to_surface_viewport(
        &mut self,
        snapshot: &RenderSnapshot,
        selection: Option<&SelectionSnapshot>,
        options: SurfaceViewportOptions<'_>,
    ) -> Result<(u16, u16), NativeTerminalError> {
        self.render_to_surface_viewport_internal(snapshot, selection, options, false)
    }

    fn render_to_surface_viewport_internal(
        &mut self,
        snapshot: &RenderSnapshot,
        selection: Option<&SelectionSnapshot>,
        options: SurfaceViewportOptions<'_>,
        include_bottom_band: bool,
    ) -> Result<(u16, u16), NativeTerminalError> {
        let SurfaceViewportOptions {
            view,
            width: surface_width_px,
            height: surface_height_px,
            format,
            viewport,
            scrollbar_overlay,
            attention_frame,
        } = options;
        let (terminal_width_px, terminal_height_px) = self.validate_and_dims(snapshot)?;
        let errors = self.gpu.error_scope();
        let right = viewport
            .x
            .checked_add(viewport.width)
            .ok_or(NativeTerminalError::LimitExceeded)?;
        let bottom = viewport
            .y
            .checked_add(viewport.height)
            .ok_or(NativeTerminalError::LimitExceeded)?;
        if viewport.width < terminal_width_px
            || viewport.height < terminal_height_px
            || right > surface_width_px
            || bottom > surface_height_px
        {
            return Err(NativeTerminalError::InvalidValue(
                "Native terminal viewport is outside the configured surface".into(),
            ));
        }

        let (atlas_handle, atlas_is_shared) = self.atlas_handle();
        let mut atlas = atlas_handle.lock();
        let (rebuilt, reused) =
            self.prepare_frame_instances(&mut atlas, atlas_is_shared, snapshot, selection)?;
        let vx = viewport.x as f32;
        let vy = viewport.y as f32;
        let images = self.image_textures.prepare(
            &self.gpu.device,
            &self.gpu.queue,
            &self.pipelines,
            snapshot,
            &self.config,
            [vx, vy],
        )?;
        let mut occluders = image_background_occluders(
            snapshot,
            &self.config,
            selection,
            self.row_cache.bg_instances(),
        );
        for rect in &mut occluders {
            rect.rect[0] += vx;
            rect.rect[1] += vy;
        }

        let default_bg_color = self.config.theme.background;
        let cache_version = self.row_cache.version();
        let bg_key = (
            cache_version,
            Some((viewport, default_bg_color.map(f32::to_bits))),
        );
        if self.last_bg_key != Some(bg_key) {
            let bg_src = self.row_cache.bg_instances();
            self.viewport_bg_scratch.clear();
            self.viewport_bg_scratch.reserve(bg_src.len() + 1);
            // Base viewport rectangle ensuring 100% native child view coverage including any residual gutter
            self.viewport_bg_scratch.push(RectInstance {
                rect: [vx, vy, viewport.width as f32, viewport.height as f32],
                color: default_bg_color,
            });
            self.viewport_bg_scratch
                .extend(bg_src.iter().map(|instance| {
                    let mut shifted = *instance;
                    shifted.rect[0] += vx;
                    shifted.rect[1] += vy;
                    shifted
                }));
            self.bg_upload_version = self.bg_upload_version.wrapping_add(1);
            self.last_bg_key = Some(bg_key);
        }

        let glyph_key = (cache_version, viewport.x, viewport.y);
        let glyph_slice: &[GlyphInstance] = if viewport.x != 0 || viewport.y != 0 {
            if self.last_glyph_key != Some(glyph_key) {
                let glyph_src = self.row_cache.glyph_instances();
                self.viewport_glyph_scratch.clear();
                self.viewport_glyph_scratch.reserve(glyph_src.len());
                self.viewport_glyph_scratch
                    .extend(glyph_src.iter().map(|instance| {
                        let mut shifted = *instance;
                        shifted.rect[0] += vx;
                        shifted.rect[1] += vy;
                        shifted
                    }));
                self.glyph_upload_version = self.glyph_upload_version.wrapping_add(1);
                self.last_glyph_key = Some(glyph_key);
            }
            &self.viewport_glyph_scratch
        } else {
            if self.last_glyph_key != Some(glyph_key) {
                self.glyph_upload_version = self.glyph_upload_version.wrapping_add(1);
                self.last_glyph_key = Some(glyph_key);
            }
            self.row_cache.glyph_instances()
        };

        self.overlay_scratch.clear();
        if let Some(overlay) = scrollbar_overlay {
            if overlay.visible {
                if let Some(metrics) = overlay.metrics {
                    if let Some(rect) = compute_scrollbar_overlay_rect(
                        viewport,
                        metrics.total,
                        metrics.offset,
                        metrics.len,
                        self.config.theme.foreground,
                    ) {
                        self.overlay_scratch.push(rect);
                    }
                }
            }
        }
        if attention_frame {
            let thickness = ATTENTION_FRAME_THICKNESS_LOGICAL_PX * self.config.device_scale_factor;
            self.overlay_scratch.extend(compute_attention_frame_rects(
                viewport,
                thickness,
                include_bottom_band,
            ));
        }

        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Native Terminal Surface Encoder"),
            });
        encode_terminal_passes_with_surface_options(
            TerminalPassResources {
                device: &self.gpu.device,
                queue: &self.gpu.queue,
                pipelines: &self.pipelines,
                uniform_buf: &self.uniform_buffer,
                uniform_bg: &self.uniform_bind_group,
                atlas_bg: &atlas.bind_group,
            },
            &mut encoder,
            TerminalPassTarget {
                view,
                format,
                width: surface_width_px,
                height: surface_height_px,
            },
            &self.viewport_bg_scratch,
            glyph_slice,
            &mut self.vertex_buffers,
            TerminalPassOptions {
                clear_color: wgpu::Color {
                    r: default_bg_color[0] as f64,
                    g: default_bg_color[1] as f64,
                    b: default_bg_color[2] as f64,
                    a: default_bg_color[3] as f64,
                },
                scissor: Some(viewport),
                overlay: &self.overlay_scratch,
                images: &images,
                image_occluders: &occluders,
                bg_version: Some(self.bg_upload_version),
                glyph_version: Some(self.glyph_upload_version),
            },
        );
        self.gpu.queue.submit(Some(encoder.finish()));
        errors.finish()?;
        Ok((rebuilt, reused))
    }

    /// Renders snapshot passes to an offscreen viewport target with readback (for verification and testing).
    pub fn render_to_offscreen_viewport(
        &mut self,
        snapshot: &RenderSnapshot,
        selection: Option<&SelectionSnapshot>,
        surface_width_px: u32,
        surface_height_px: u32,
        viewport: PhysicalBounds,
    ) -> Result<OffscreenFrame, NativeTerminalError> {
        self.render_to_offscreen_viewport_with_overlay(
            snapshot,
            selection,
            surface_width_px,
            surface_height_px,
            viewport,
            None,
        )
    }

    /// Renders snapshot passes with an optional scrollbar overlay to an offscreen viewport target.
    pub fn render_to_offscreen_viewport_with_overlay(
        &mut self,
        snapshot: &RenderSnapshot,
        selection: Option<&SelectionSnapshot>,
        surface_width_px: u32,
        surface_height_px: u32,
        viewport: PhysicalBounds,
        scrollbar_overlay: Option<&ScrollbarOverlayState>,
    ) -> Result<OffscreenFrame, NativeTerminalError> {
        self.render_to_offscreen_viewport_with_overlay_and_attention(
            snapshot,
            selection,
            OffscreenViewportOptions {
                width: surface_width_px,
                height: surface_height_px,
                viewport,
                scrollbar_overlay,
                attention_frame: false,
            },
        )
    }

    /// Renders snapshot passes with an optional scrollbar overlay and attention frame to an offscreen viewport target.
    pub fn render_to_offscreen_viewport_with_overlay_and_attention(
        &mut self,
        snapshot: &RenderSnapshot,
        selection: Option<&SelectionSnapshot>,
        options: OffscreenViewportOptions<'_>,
    ) -> Result<OffscreenFrame, NativeTerminalError> {
        let OffscreenViewportOptions {
            width: surface_width_px,
            height: surface_height_px,
            viewport,
            scrollbar_overlay,
            attention_frame,
        } = options;
        let errors = self.gpu.error_scope();
        let target = RenderTarget::new(&self.gpu.device, surface_width_px, surface_height_px);
        let (rebuilt, reused) = self.render_to_surface_viewport_internal(
            snapshot,
            selection,
            SurfaceViewportOptions {
                view: &target.view,
                width: surface_width_px,
                height: surface_height_px,
                format: TARGET_FORMAT,
                viewport,
                scrollbar_overlay,
                attention_frame,
            },
            true,
        )?;

        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Offscreen Viewport Readback Encoder"),
            });
        target.copy_to_staging(&mut encoder);
        self.gpu.queue.submit(Some(encoder.finish()));
        errors.finish()?;

        let errors = self.gpu.error_scope();
        let mut frame = target.readback_frame(&self.gpu.device, snapshot.rows)?;
        errors.finish()?;

        frame.rebuilt_row_count = rebuilt;
        frame.reused_row_count = reused;
        Ok(frame)
    }

    #[cfg(test)]
    fn reset_atlas_layers_for_test(&mut self, dimension: u32, layer_count: u32) {
        self.atlas.lock().reset_layers_for_test(
            &self.gpu.device,
            &self.pipelines.atlas_layout,
            dimension,
            layer_count,
        );
    }

    #[cfg(test)]
    fn atlas(&self) -> parking_lot::MappedMutexGuard<'_, super::atlas::GlyphAtlas> {
        parking_lot::MutexGuard::map(self.atlas.lock(), |shared| &mut shared.atlas)
    }

    pub fn glyph_atlas_stats(&self) -> GlyphAtlasStats {
        self.atlas.lock().atlas.stats(&self.config)
    }

    /// Leaves the shared atlas; it may shrink to what the remaining holders show.
    fn release_atlas(&self) {
        let remaining_holders = Arc::strong_count(&self.atlas) - 1;
        self.atlas.lock().release_holder(
            self.atlas_holder,
            remaining_holders,
            &self.gpu.device,
            &self.pipelines.atlas_layout,
            &self.config,
        );
    }

    fn validate_and_dims(&self, snap: &RenderSnapshot) -> Result<(u32, u32), NativeTerminalError> {
        if snap.cols == 0 || snap.rows == 0 {
            return Err(NativeTerminalError::InvalidDimensions(snap.cols, snap.rows));
        }
        let w = (snap.cols as u32)
            .checked_mul(self.config.cell_width_px)
            .ok_or(NativeTerminalError::InvalidDimensions(snap.cols, snap.rows))?;
        let h = (snap.rows as u32)
            .checked_mul(self.config.cell_height_px)
            .ok_or(NativeTerminalError::InvalidDimensions(snap.cols, snap.rows))?;
        if w == 0 || h == 0 || w > 16384 || h > 16384 {
            return Err(NativeTerminalError::InvalidDimensions(snap.cols, snap.rows));
        }
        Ok((w, h))
    }
}

impl Drop for NativeTerminalRenderer {
    fn drop(&mut self) {
        self.release_atlas();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::{CursorSnapshot, CursorVisualStyle};
    use crate::renderer::atlas::rasterization_count;
    use crate::renderer::rasterizer::rasterize_glyph_with_scale;
    use crate::snapshot::{CellSnapshot, CellWide};

    #[test]
    fn surface_renderers_share_the_gpu_device_and_queue() {
        let first =
            NativeTerminalRenderer::with_shared_surface_gpu(RendererConfig::default()).unwrap();
        let second =
            NativeTerminalRenderer::with_shared_surface_gpu(RendererConfig::default()).unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &first.gpu.device,
            &second.gpu.device
        ));
        assert!(std::sync::Arc::ptr_eq(&first.gpu.queue, &second.gpu.queue));
        assert!(std::sync::Arc::ptr_eq(&first.pipelines, &second.pipelines));
    }

    #[test]
    fn a_gpu_error_from_another_thread_does_not_fail_a_terminal_frame() {
        let mut renderer = NativeTerminalRenderer::new(dense_config()).expect("real GPU");
        let snapshot = dense_snapshot(2, 1, 0, 1);
        let device = std::sync::Arc::clone(&renderer.gpu.device);
        // Remote desktop video uses this device from its own thread.
        std::thread::spawn(move || {
            let _invalid = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("invalid buffer of another surface"),
                size: 4,
                usage: wgpu::BufferUsages::empty(),
                mapped_at_creation: false,
            });
        })
        .join()
        .unwrap();
        renderer
            .render_snapshot(&snapshot, None)
            .expect("another surface's GPU error must not drop this frame");
    }

    #[test]
    fn a_terminal_frame_reports_its_own_gpu_error_once() {
        let mut renderer = NativeTerminalRenderer::new(dense_config()).expect("real GPU");
        let snapshot = dense_snapshot(2, 1, 0, 1);
        let target = RenderTarget::new(&renderer.gpu.device, 64, 64);
        let mismatched = wgpu::TextureFormat::Bgra8Unorm;
        assert_ne!(mismatched, TARGET_FORMAT);
        assert!(matches!(
            renderer.render_to_surface_view(&snapshot, None, &target.view, 64, 64, mismatched),
            Err(NativeTerminalError::GpuPipelineError(_))
        ));
        renderer
            .render_to_surface_view(&snapshot, None, &target.view, 64, 64, TARGET_FORMAT)
            .expect("a reported error must not fail the next frame");
    }

    // Shared-surface tests use cell sizes no other test uses, so their atlas keys stay private.
    fn shared_surface_renderer(config: RendererConfig) -> NativeTerminalRenderer {
        NativeTerminalRenderer::with_shared_surface_gpu(config).expect("real GPU")
    }

    fn independent_frame(config: RendererConfig, snapshot: &RenderSnapshot) -> OffscreenFrame {
        NativeTerminalRenderer::new(config)
            .expect("real GPU")
            .render_snapshot(snapshot, None)
            .unwrap()
    }

    #[test]
    fn surface_renderers_share_one_atlas_per_font_configuration_until_the_last_drops() {
        let config = RendererConfig {
            cell_width_px: 13,
            cell_height_px: 29,
            device_scale_factor: 1.0,
            ..dense_config()
        };
        let first = shared_surface_renderer(config);
        let second = shared_surface_renderer(config);
        assert!(Arc::ptr_eq(&first.atlas, &second.atlas));
        let larger_font = shared_surface_renderer(RendererConfig {
            cell_width_px: 15,
            cell_height_px: 31,
            ..config
        });
        assert!(!Arc::ptr_eq(&first.atlas, &larger_font.atlas));
        let other_scale = shared_surface_renderer(RendererConfig {
            device_scale_factor: 2.0,
            ..config
        });
        assert!(!Arc::ptr_eq(&first.atlas, &other_scale.atlas));

        let atlas = Arc::downgrade(&first.atlas);
        drop(first);
        assert!(
            atlas.upgrade().is_some(),
            "a remaining holder keeps the atlas"
        );
        drop(second);
        assert!(
            atlas.upgrade().is_none(),
            "the last holder evicts the atlas"
        );
        let rejoined = shared_surface_renderer(config);
        assert_eq!(rejoined.glyph_atlas_stats().entry_count, 0);
    }

    #[test]
    fn shared_atlas_frames_match_independent_renderers_across_font_sizes_and_dpi_moves() {
        let large = RendererConfig {
            cell_width_px: 17,
            cell_height_px: 33,
            ..dense_config()
        };
        let small = RendererConfig {
            cell_width_px: 9,
            cell_height_px: 17,
            device_scale_factor: 1.0,
            ..dense_config()
        };
        let left_text = dense_snapshot(40, 6, 0, 100);
        let right_text = dense_snapshot(40, 6, 50, 100);
        let mut left = shared_surface_renderer(large);
        let mut right = shared_surface_renderer(large);
        let mut other = shared_surface_renderer(small);
        assert!(Arc::ptr_eq(&left.atlas, &right.atlas));
        assert!(!Arc::ptr_eq(&left.atlas, &other.atlas));

        let left_expected = independent_frame(large, &left_text);
        let right_expected = independent_frame(large, &right_text);
        let small_expected = independent_frame(small, &right_text);
        assert!(left_expected.pixels.iter().any(|&b| b != 0 && b != 255));
        for round in 0..2 {
            let frame = left.render_snapshot(&left_text, None).unwrap();
            assert_eq!(frame.pixels, left_expected.pixels, "left round {round}");
            save_frame(&format!("shared-left-{round}"), &frame);
            let frame = right.render_snapshot(&right_text, None).unwrap();
            assert_eq!(frame.pixels, right_expected.pixels, "right round {round}");
            save_frame(&format!("shared-right-{round}"), &frame);
            let frame = other.render_snapshot(&right_text, None).unwrap();
            assert_eq!(
                frame.pixels, small_expected.pixels,
                "small font round {round}"
            );
            save_frame(&format!("shared-small-font-{round}"), &frame);
        }

        // A pane moved to the other display adopts that display's configuration and atlas.
        other.update_config(large).unwrap();
        assert!(Arc::ptr_eq(&other.atlas, &left.atlas));
        let moved = other.render_snapshot(&left_text, None).unwrap();
        assert_eq!(moved.pixels, left_expected.pixels);
        save_frame("shared-dpi-moved", &moved);
        let frame = right.render_snapshot(&right_text, None).unwrap();
        assert_eq!(frame.pixels, right_expected.pixels);
    }

    #[test]
    fn panes_overflowing_a_shared_atlas_grow_it_instead_of_evicting_each_other() {
        // 32x31 wide slots: 1023 fit the base 1024 atlas, so two 900-glyph panes overflow it.
        let config = RendererConfig {
            cell_width_px: 16,
            cell_height_px: 31,
            ..dense_config()
        };
        let first_text = dense_snapshot(80, 23, 0, 900);
        let second_text = dense_snapshot(80, 23, 900, 900);
        let mut first = shared_surface_renderer(config);
        let mut second = shared_surface_renderer(config);
        first.reset_atlas_layers_for_test(1024, 1);
        first.render_snapshot(&first_text, None).unwrap();
        assert_eq!(first.atlas().dimension, 1024);

        let second_frame = second.render_snapshot(&second_text, None).unwrap();
        assert_eq!(second.atlas().dimension, 2048);
        let first_frame = first.render_snapshot(&first_text, None).unwrap();
        let second_again = second.render_snapshot(&second_text, None).unwrap();
        assert_eq!(
            (
                second_again.rebuilt_row_count,
                second_again.reused_row_count
            ),
            (0, 23),
            "the other pane's frame must not evict this pane's glyphs"
        );
        assert_eq!(second.atlas().growth_count, 1);
        assert_eq!(second.glyph_atlas_stats().entry_count, 1800);
        assert_eq!(
            first_frame.pixels,
            independent_frame(config, &first_text).pixels
        );
        assert_eq!(second_frame.pixels, second_again.pixels);
        assert_eq!(
            second_again.pixels,
            independent_frame(config, &second_text).pixels
        );
        let before = rasterization_count();
        first.render_snapshot(&first_text, None).unwrap();
        second.render_snapshot(&second_text, None).unwrap();
        assert_eq!(
            rasterization_count(),
            before,
            "settled shared frames rasterize nothing"
        );
    }

    #[test]
    fn identical_frames_rasterize_only_the_first_time() {
        let snapshot = dense_snapshot(40, 2, 200, 40);
        let mut lone = NativeTerminalRenderer::new(dense_config()).unwrap();
        // 32x29 wide slots; the two panes' 80 glyphs fit the base atlas together.
        let shared_config = RendererConfig {
            cell_width_px: 16,
            cell_height_px: 29,
            ..dense_config()
        };
        let other_text = dense_snapshot(40, 2, 240, 40);
        let mut left = shared_surface_renderer(shared_config);
        let mut right = shared_surface_renderer(shared_config);
        let mut lone_counts = Vec::new();
        let mut shared_counts = Vec::new();
        for _ in 0..3 {
            let before = rasterization_count();
            lone.render_snapshot(&snapshot, None).unwrap();
            lone_counts.push(rasterization_count() - before);
            let before = rasterization_count();
            left.render_snapshot(&snapshot, None).unwrap();
            right.render_snapshot(&other_text, None).unwrap();
            shared_counts.push(rasterization_count() - before);
        }
        println!("RASTERIZATIONS lone={lone_counts:?} shared={shared_counts:?}");
        assert_eq!(lone_counts, [40, 0, 0]);
        assert_eq!(shared_counts, [80, 0, 0]);
    }

    #[test]
    fn same_font_renderers_share_one_atlas_allocation_for_1_4_and_12_panes() {
        let config = RendererConfig {
            cell_width_px: 18,
            cell_height_px: 35,
            ..dense_config()
        };
        let snapshot = dense_snapshot(40, 3, 300, 60);
        let mut renderers: Vec<NativeTerminalRenderer> = Vec::new();
        let mut totals = Vec::new();
        for panes in [1, 4, 12] {
            while renderers.len() < panes {
                renderers.push(shared_surface_renderer(config));
            }
            for renderer in &mut renderers {
                renderer.render_snapshot(&snapshot, None).unwrap();
            }
            let mut atlases = Vec::new();
            let mut bytes = 0;
            for renderer in &renderers {
                if !atlases.contains(&Arc::as_ptr(&renderer.atlas)) {
                    atlases.push(Arc::as_ptr(&renderer.atlas));
                    bytes += renderer.glyph_atlas_stats().allocated_bytes;
                }
            }
            totals.push((panes, atlases.len(), bytes));
        }
        let per_renderer = NativeTerminalRenderer::new(config)
            .unwrap()
            .glyph_atlas_stats()
            .allocated_bytes;
        println!(
            "ATLAS_ACCOUNTING (panes, atlases, bytes)={totals:?} unshared_per_pane={per_renderer}"
        );
        assert!(totals
            .iter()
            .all(|&(_, atlases, bytes)| atlases == 1 && bytes == totals[0].2));
        assert_eq!(
            totals[0].2,
            1024 * 1024 * renderers[0].atlas().layer_count as usize * 5
                + 60 * std::mem::size_of::<(
                    super::super::atlas::GlyphKey,
                    super::super::atlas::AtlasEntry,
                )>()
        );
    }

    #[test]
    fn shared_atlas_under_churn_stays_within_one_growth_step_of_a_lone_pane() {
        // 32x30 wide slots: 1054 fit 1024 and 4216 fit 2048.
        let config = RendererConfig {
            cell_width_px: 16,
            cell_height_px: 30,
            ..dense_config()
        };
        let quiet_text = dense_snapshot(80, 23, 0, 900);
        let mut quiet = shared_surface_renderer(config);
        let mut busy = shared_surface_renderer(config);
        let mut lone = NativeTerminalRenderer::new(config).unwrap();
        // Every frame streams 900 glyphs the atlas has not seen in the last frames.
        let stream = |frame: u32| dense_snapshot(80, 23, 900 + (frame % 11) * 900, 900);
        for frame in 0..12 {
            let streamed = stream(frame);
            quiet.render_snapshot(&quiet_text, None).unwrap();
            busy.render_snapshot(&streamed, None).unwrap();
            lone.render_snapshot(&streamed, None).unwrap();
            let (shared, alone) = (busy.atlas().dimension, lone.atlas().dimension);
            let texture_bytes = |dimension: u32| dimension as usize * dimension as usize * 5;
            println!(
                "CHURN frame={frame} shared={shared} ({} B) lone={alone} ({} B)",
                texture_bytes(shared),
                texture_bytes(alone)
            );
            assert!(
                texture_bytes(shared) <= texture_bytes(alone * 2),
                "frame {frame}: shared {shared} exceeds one growth step over lone {alone}"
            );
        }
        let quiet_frame = quiet.render_snapshot(&quiet_text, None).unwrap();
        assert_eq!(
            quiet_frame.pixels,
            independent_frame(config, &quiet_text).pixels
        );
        let streamed = stream(11);
        let busy_frame = busy.render_snapshot(&streamed, None).unwrap();
        assert_eq!(
            busy_frame.pixels,
            independent_frame(config, &streamed).pixels
        );

        // When the quiet pane closes, the busy pane's glyphs fit the base atlas again.
        drop(quiet);
        assert_eq!(busy.atlas().dimension, 1024);
        let busy_frame = busy.render_snapshot(&streamed, None).unwrap();
        assert_eq!(
            busy_frame.pixels,
            independent_frame(config, &streamed).pixels
        );
    }

    #[test]
    fn theme_only_update_config_preserves_glyph_atlas_and_recolors_rows() {
        let initial = dense_config();
        let mut renderer = NativeTerminalRenderer::new(initial).unwrap();
        let snapshot = dense_snapshot(8, 2, 0, 4);
        let before = renderer.render_snapshot(&snapshot, None).unwrap();
        let gen_before = renderer.atlas().generation;
        let entries_before = renderer.glyph_atlas_stats().entry_count;
        assert!(entries_before > 0);

        let rethemed = RendererConfig {
            theme: super::super::types::RendererTheme {
                background: [0.1, 0.2, 0.3, 1.0],
                foreground: [0.9, 0.8, 0.1, 1.0],
                ..initial.theme
            },
            ..initial
        };
        renderer.update_config(rethemed).unwrap();
        assert_eq!(renderer.atlas().generation, gen_before);
        assert_eq!(renderer.glyph_atlas_stats().entry_count, entries_before);

        let after = renderer.render_snapshot(&snapshot, None).unwrap();
        assert_eq!(renderer.atlas().generation, gen_before);
        assert_eq!(renderer.glyph_atlas_stats().entry_count, entries_before);
        assert_eq!(after.rebuilt_row_count, snapshot.rows);
        assert_eq!(after.reused_row_count, 0);
        assert_ne!(before.pixels, after.pixels);
    }

    #[test]
    fn reusable_vertex_buffers_do_not_reallocate_on_steady_state_frames() {
        let mut renderer = NativeTerminalRenderer::new(dense_config()).unwrap();
        let snapshot = dense_snapshot(8, 2, 0, 4);
        let first = renderer.render_snapshot(&snapshot, None).unwrap();
        let second = renderer.render_snapshot(&snapshot, None).unwrap();
        assert_eq!(first.pixels, second.pixels);
        assert_eq!(renderer.vertex_buffers.allocation_counts(), (1, 1, 0, 0));
    }

    fn dense_config() -> RendererConfig {
        RendererConfig {
            cell_width_px: 16,
            cell_height_px: 32,
            device_scale_factor: 2.0,
            theme: super::super::types::RendererTheme {
                background: [0.0, 0.0, 0.0, 1.0],
                foreground: [1.0; 4],
                ..Default::default()
            },
        }
    }

    fn hangul(index: u32) -> String {
        char::from_u32(0xAC00 + index).unwrap().to_string()
    }

    fn dense_snapshot(cols: u16, rows: u16, start: u32, count: usize) -> RenderSnapshot {
        let mut grid = vec![vec![CellSnapshot::default(); cols as usize]; rows as usize];
        for i in 0..count {
            let row = i / (cols as usize / 2);
            let col = (i % (cols as usize / 2)) * 2;
            grid[row][col] = CellSnapshot {
                text: hangul(start + i as u32).into(),
                wide: CellWide::Wide,
                ..Default::default()
            };
            grid[row][col + 1].wide = CellWide::SpacerTail;
        }
        RenderSnapshot {
            cols,
            images: Vec::new(),
            rows,
            grid: grid.into_iter().map(Arc::new).collect(),
            cursor: CursorSnapshot {
                x: 0,
                y: 0,
                visible: false,
                blinking: false,
                wide_tail: false,
                visual_style: CursorVisualStyle::Block,
            },
        }
    }

    fn save_frame(name: &str, frame: &OffscreenFrame) {
        if let Some(dir) = std::env::var_os("ATLAS_EVIDENCE_DIR") {
            let dir = std::path::PathBuf::from(dir);
            std::fs::create_dir_all(&dir).unwrap();
            frame.save_png(dir.join(format!("{name}.png"))).unwrap();
            std::fs::write(dir.join(format!("{name}.rgba")), &frame.pixels).unwrap();
            std::fs::write(
                dir.join(format!("{name}.txt")),
                format!(
                    "RGBA8 {}x{} rebuilt={} reused={}\n",
                    frame.width_px,
                    frame.height_px,
                    frame.rebuilt_row_count,
                    frame.reused_row_count
                ),
            )
            .unwrap();
        }
    }

    fn ink_origins(frame: &OffscreenFrame, cols: u16, count: usize) -> Vec<usize> {
        (0..count)
            .filter(|&i| {
                let x = (i % (cols as usize / 2)) * 32;
                let y = (i / (cols as usize / 2)) * 32;
                (y..y + 32).any(|py| {
                    (x..x + 32).any(|px| frame.pixels[(py * frame.width_px as usize + px) * 4] != 0)
                })
            })
            .collect()
    }

    #[test]
    fn all_visible_glyphs_survive_when_dense_2x_working_set_repeats() {
        // Given: 1000 distinct covered wide glyphs, not whitespace or tofu empties.
        let mut renderer = NativeTerminalRenderer::new(dense_config()).expect("real GPU");
        println!("adapter={:?}", renderer.adapter_info());
        let snapshot = dense_snapshot(80, 25, 0, 1000);
        for i in 0..1000 {
            assert!(
                rasterize_glyph_with_scale(&hangul(i), 32, 32, false, false, 2.0)
                    .buffer()
                    .iter()
                    .any(|&b| b != 0),
                "fixture ink {i}"
            );
        }
        // When: render both frames before asserting so RED observes the repeated omission.
        let first = renderer.render_snapshot(&snapshot, None).unwrap();
        let second = renderer.render_snapshot(&snapshot, None).unwrap();
        save_frame("dense-f0", &first);
        save_frame("dense-f1", &second);
        let origins = [
            ink_origins(&first, 80, 1000),
            ink_origins(&second, 80, 1000),
        ];
        println!(
            "ink origins F0={} F1={} stats={:?}",
            origins[0].len(),
            origins[1].len(),
            renderer.glyph_atlas_stats()
        );
        // Then: every origin has ink in both actual GPU readbacks, with row reuse on F1.
        for observed in origins {
            assert_eq!(observed, (0..1000).collect::<Vec<_>>());
        }
        assert_eq!(renderer.glyph_atlas_stats().entry_count, 1000);
        assert_eq!((second.rebuilt_row_count, second.reused_row_count), (0, 25));
        assert_eq!(first.pixels, second.pixels);
    }

    fn tile(frame: &OffscreenFrame, x: usize, y: usize, width: usize, height: usize) -> Vec<u8> {
        (y..y + height)
            .flat_map(|row| {
                let start = (row * frame.width_px as usize + x) * 4;
                frame.pixels[start..start + width * 4].iter().copied()
            })
            .collect()
    }

    #[test]
    fn dense_working_set_grows_across_multiple_atlas_sizes() {
        // Given: 4000 keys exceed both 1024 (992 slots) and 2048 (3968 slots).
        let mut renderer = NativeTerminalRenderer::new(dense_config()).unwrap();
        let snapshot = dense_snapshot(160, 50, 0, 4000);
        // When: the actual offscreen entry prepares and submits two frames.
        let first = renderer.render_snapshot(&snapshot, None).unwrap();
        let second = renderer.render_snapshot(&snapshot, None).unwrap();
        save_frame("dense4000-f0", &first);
        save_frame("dense4000-f1", &second);
        // Then: one allocation jumps directly to 2048 across the 4-layer D2Array atlas (4*992=3968 < 4000 <= 4*3968).
        assert_eq!(renderer.atlas().dimension, 2048);
        assert_eq!(renderer.atlas().growth_count, 1);
        assert_eq!(renderer.glyph_atlas_stats().entry_count, 4000);
        assert_eq!((second.rebuilt_row_count, second.reused_row_count), (0, 50));
        assert_eq!(first.pixels, second.pixels);
        for start in (0..4000).step_by(640) {
            let count = (4000 - start).min(640);
            let mut reference = NativeTerminalRenderer::new(dense_config()).unwrap();
            let batch = reference
                .render_snapshot(&dense_snapshot(160, 8, start as u32, count), None)
                .unwrap();
            assert_eq!(
                reference.atlas().dimension,
                1024,
                "independent batch fits base"
            );
            save_frame(&format!("dense4000-reference-{start}"), &batch);
            for i in 0..count {
                let expected = tile(&batch, (i % 80) * 32, (i / 80) * 32, 32, 32);
                assert!(
                    expected.as_chunks::<4>().0.iter().any(|p| p[0] != 0),
                    "reference ink {}",
                    start + i
                );
                let actual = tile(
                    &first,
                    ((start + i) % 80) * 32,
                    ((start + i) / 80) * 32,
                    32,
                    32,
                );
                assert_eq!(actual, expected, "full tile {}", start + i);
            }
        }
        let stats = renderer.glyph_atlas_stats();
        let atlas = renderer.atlas();
        println!(
            "4000 exact full tiles; dimension={} growths={} stats={:?}",
            atlas.dimension, atlas.growth_count, stats
        );
    }

    #[test]
    fn oversized_glyph_is_rejected_before_shelf_placement() {
        // Given: each allocation extent independently exceeds the controlled cap.
        for (cell_width_px, cell_height_px) in [(600, 32), (16, 1200)] {
            let config = RendererConfig {
                cell_width_px,
                cell_height_px,
                ..dense_config()
            };
            let snapshot = dense_snapshot(2, 1, 0, 1);
            let mut renderer = NativeTerminalRenderer::new(config).unwrap();
            renderer.atlas().max_dimension = 1024;
            let errors = renderer.gpu.error_scope();
            // When/Then: a real render rejects before texture upload/target creation.
            assert!(matches!(
                renderer.render_snapshot(&snapshot, None),
                Err(NativeTerminalError::LimitExceeded)
            ));
            assert_eq!(renderer.atlas().stats(&config).entry_count, 0);
            assert!(renderer.target.is_none());
            errors.finish().unwrap();
            // The final non-power-of-two candidate is also considered, not skipped.
            renderer.atlas().max_dimension = 1500;
            let actual = renderer.render_snapshot(&snapshot, None).unwrap();
            let mut fresh = NativeTerminalRenderer::new(config).unwrap();
            let expected = fresh.render_snapshot(&snapshot, None).unwrap();
            assert!(expected.pixels.as_chunks::<4>().0.iter().any(|p| p[0] != 0));
            assert_eq!(renderer.atlas().dimension, 1500);
            assert_eq!(actual.pixels, expected.pixels);
            save_frame(
                &format!("oversized-{cell_width_px}-{cell_height_px}"),
                &actual,
            );
        }
    }

    #[test]
    fn empty_rasters_do_not_force_atlas_growth_under_pressure() {
        // Given: full historical shelves and 1000 visible keys, only 992 with ink.
        let config = dense_config();
        let mut renderer = NativeTerminalRenderer::new(config).unwrap();
        renderer.reset_atlas_layers_for_test(1024, 1);
        renderer.atlas().max_dimension = 1024;
        for i in 0..992 {
            assert!(renderer
                .atlas()
                .get_or_insert(&hangul(i), false, false, true, &config, &renderer.gpu.queue)
                .unwrap()
                .is_some());
        }
        let mut snapshot = dense_snapshot(80, 25, 0, 1000);
        for i in 991..999 {
            let text = char::from_u32(0x10FFF0 + (i - 991) as u32)
                .unwrap()
                .to_string();
            assert!(!text.chars().all(char::is_whitespace));
            let raster = rasterize_glyph_with_scale(&text, 32, 32, false, false, 2.0);
            assert!(!raster.is_color());
            assert!(
                raster.buffer().iter().all(|&b| b == 0),
                "fixture must be empty"
            );
            Arc::make_mut(&mut snapshot.grid[i / 40])[(i % 40) * 2].text = text.into();
        }
        // When: the last new covered key forces recovery with the empty classifications.
        let frame = renderer.render_snapshot(&snapshot, None).unwrap();
        let mut fresh = NativeTerminalRenderer::new(config).unwrap();
        let reference = fresh.render_snapshot(&snapshot, None).unwrap();
        // Then: no false cap failure or growth; every covered and empty pixel matches.
        assert_eq!(renderer.atlas().dimension, 1024);
        assert_eq!(renderer.atlas().growth_count, 0);
        assert_eq!(renderer.preparation_attempts, 2);
        assert_eq!(renderer.glyph_atlas_stats().entry_count, 992);
        assert_eq!(ink_origins(&reference, 80, 1000).len(), 992);
        assert_eq!(frame.pixels, reference.pixels);
        save_frame("empty-pressure", &frame);
        save_frame("empty-reference", &reference);
    }

    #[test]
    fn failed_frame_cannot_be_reused_as_partial_success() {
        let snapshot = dense_snapshot(80, 25, 0, 1000);
        let small = dense_snapshot(2, 1, 11171, 1);
        let mut fresh = NativeTerminalRenderer::new(dense_config()).unwrap();
        let reference = fresh.render_snapshot(&small, None).unwrap();
        assert_eq!(ink_origins(&reference, 2, 1), vec![0]);
        for second_pass_fault in [false, true] {
            // Given: either a true cap or an unexpected Full after a complete cached row.
            let mut renderer = NativeTerminalRenderer::new(dense_config()).unwrap();
            renderer.reset_atlas_layers_for_test(1024, 1);
            if second_pass_fault {
                renderer.fail_rebuild_after = Some(40);
            } else {
                renderer.atlas().max_dimension = 1024;
            }
            // When/Then: identical failed inputs remain typed errors, never cache hits.
            for _ in 0..3 {
                assert!(matches!(
                    renderer.render_snapshot(&snapshot, None),
                    Err(NativeTerminalError::LimitExceeded)
                ));
                assert_eq!(
                    renderer.preparation_attempts,
                    if second_pass_fault { 2 } else { 1 }
                );
                assert!(
                    renderer.target.is_none(),
                    "no encoding target for failed frame"
                );
            }
            renderer.fail_rebuild_after = None;
            renderer.atlas().fail_after_insertions = None;
            let recovered = renderer.render_snapshot(&small, None).unwrap();
            assert_eq!(recovered.pixels, reference.pixels);
            save_frame(&format!("failure-recovery-{second_pass_fault}"), &recovered);
            println!(
                "repeated failures fault={second_pass_fault}; smaller recovery exact; stats={:?}",
                renderer.glyph_atlas_stats()
            );
        }
    }

    #[test]
    fn surface_entry_paths_complete_dense_frames_before_submission() {
        let snapshot = dense_snapshot(80, 25, 0, 1000);
        let mut reference = NativeTerminalRenderer::new(dense_config()).unwrap();
        let expected = reference.render_snapshot(&snapshot, None).unwrap();
        // Given: fresh renderers, so each public surface entry must recover itself.
        for viewport_path in [false, true] {
            let mut renderer = NativeTerminalRenderer::new(dense_config()).unwrap();
            renderer.reset_atlas_layers_for_test(1024, 1);
            let (x, y) = if viewport_path { (32, 64) } else { (0, 0) };
            let (width, height) = (1280 + x * 2, 800 + y * 2);
            let target = RenderTarget::new(&renderer.gpu.device, width, height);
            // When: call the actual public API, then copy its entire attachment.
            if viewport_path {
                renderer
                    .render_to_surface_viewport(
                        &snapshot,
                        None,
                        SurfaceViewportOptions {
                            view: &target.view,
                            width,
                            height,
                            format: TARGET_FORMAT,
                            viewport: PhysicalBounds {
                                x,
                                y,
                                width: 1280,
                                height: 800,
                            },
                            scrollbar_overlay: None,
                            attention_frame: false,
                        },
                    )
                    .unwrap();
            } else {
                renderer
                    .render_to_surface_view(
                        &snapshot,
                        None,
                        &target.view,
                        width,
                        height,
                        TARGET_FORMAT,
                    )
                    .unwrap();
            }
            let errors = renderer.gpu.error_scope();
            let mut encoder = renderer
                .gpu
                .device
                .create_command_encoder(&Default::default());
            target.copy_to_staging(&mut encoder);
            renderer.gpu.queue.submit(Some(encoder.finish()));
            let actual = target.readback_frame(&renderer.gpu.device, 25).unwrap();
            errors.finish().unwrap();
            // Then: all terminal pixels equal the independently rendered offscreen frame.
            assert_eq!(renderer.atlas().growth_count, 1);
            assert_eq!(
                tile(&actual, x as usize, y as usize, 1280, 800),
                expected.pixels
            );
            for py in 0..height {
                for px in 0..width {
                    if px < x || px >= x + 1280 || py < y || py >= y + 800 {
                        assert_eq!(
                            tile(&actual, px as usize, py as usize, 1, 1),
                            [0, 0, 0, 255]
                        );
                    }
                }
            }
            save_frame(&format!("surface-viewport-{viewport_path}"), &actual);
        }
    }

    #[test]
    fn kitty_images_reach_each_surface_entry_and_reuse_texture_uploads() {
        use crate::{NativeTerminal, TerminalEngine};
        let config = RendererConfig {
            cell_width_px: 8,
            cell_height_px: 8,
            ..Default::default()
        };
        let mut terminal = NativeTerminal::new(8, 6).unwrap();
        terminal.resize(8, 6, 8, 8).unwrap();
        terminal
            .feed(b"\x1b[?25l\x1b[2;2H\x1b_Ga=T,f=32,s=1,v=1,i=1,c=2,r=2,C=1;/wAAgA==\x1b\\")
            .unwrap();
        let snapshot = terminal.render_snapshot().unwrap();
        let mut reference = NativeTerminalRenderer::new(config).unwrap();
        let expected = reference.render_snapshot(&snapshot, None).unwrap();
        let repeated = reference.render_snapshot(&snapshot, None).unwrap();
        assert_eq!(expected.pixels, repeated.pixels);
        assert_eq!(reference.image_textures.upload_count, 1);
        assert_eq!(
            (repeated.rebuilt_row_count, repeated.reused_row_count),
            (0, 6)
        );
        let pixel = tile(&expected, 12, 12, 1, 1);
        let bg = config.theme.background;
        for channel in 0..3 {
            let foreground = if channel == 0 { 255.0 } else { 0.0 };
            let blended = (foreground * 128.0 / 255.0 + bg[channel] * 127.0).round() as i16;
            assert!(
                (pixel[channel] as i16 - blended).abs() <= 1,
                "straight alpha channel {channel}"
            );
        }
        for viewport in [false, true] {
            let mut renderer = NativeTerminalRenderer::new(config).unwrap();
            let (x, y) = if viewport { (8, 8) } else { (0, 0) };
            let target = RenderTarget::new(&renderer.gpu.device, 64 + x * 2, 48 + y * 2);
            if viewport {
                renderer
                    .render_to_surface_viewport(
                        &snapshot,
                        None,
                        SurfaceViewportOptions {
                            view: &target.view,
                            width: target.width,
                            height: target.height,
                            format: TARGET_FORMAT,
                            viewport: PhysicalBounds {
                                x,
                                y,
                                width: 64,
                                height: 48,
                            },
                            scrollbar_overlay: None,
                            attention_frame: false,
                        },
                    )
                    .unwrap();
            } else {
                renderer
                    .render_to_surface_view(
                        &snapshot,
                        None,
                        &target.view,
                        target.width,
                        target.height,
                        TARGET_FORMAT,
                    )
                    .unwrap();
            }
            let mut encoder = renderer
                .gpu
                .device
                .create_command_encoder(&Default::default());
            target.copy_to_staging(&mut encoder);
            renderer.gpu.queue.submit(Some(encoder.finish()));
            let frame = target.readback_frame(&renderer.gpu.device, 6).unwrap();
            assert_eq!(
                tile(&frame, x as usize, y as usize, 64, 48),
                expected.pixels
            );
            assert_eq!(renderer.image_textures.upload_count, 1);
        }
    }

    #[test]
    fn kitty_z_layers_preserve_explicit_background_and_text() {
        use crate::{NativeTerminal, TerminalEngine};
        let config = RendererConfig {
            cell_width_px: 8,
            cell_height_px: 16,
            ..Default::default()
        };
        let mut terminal = NativeTerminal::new(4, 2).unwrap();
        terminal.resize(4, 2, 8, 16).unwrap();
        terminal
            .feed(b"\x1b[?25l\x1b[48;2;0;255;0m \x1b[0m\x1b[38;2;255;255;255mM\x1b[H")
            .unwrap();
        let mut renderer = NativeTerminalRenderer::new(config).unwrap();
        for z in [-2147483648i32, -1, 0] {
            terminal
                .feed(
                    format!("\x1b[H\x1b_Ga=T,f=24,s=1,v=1,i=1,c=3,r=1,C=1,z={z};/wAA\x1b\\")
                        .as_bytes(),
                )
                .unwrap();
            let frame = renderer
                .render_snapshot(&terminal.render_snapshot().unwrap(), None)
                .unwrap();
            assert_eq!(
                tile(&frame, 4, 8, 1, 1),
                if z == i32::MIN {
                    vec![0, 255, 0, 255]
                } else {
                    vec![255, 0, 0, 255]
                }
            );
            assert_eq!(tile(&frame, 20, 8, 1, 1), [255, 0, 0, 255]);
            let text_cell = tile(&frame, 8, 0, 8, 16);
            assert_eq!(
                text_cell.as_chunks::<4>().0.iter().any(|p| p[1] != 0),
                z < 0,
                "text z={z}"
            );
        }
        assert_eq!(renderer.image_textures.sampler_create_count, 1);
    }

    fn assert_payload(renderer: &NativeTerminalRenderer, label: &str) {
        let config = renderer.config();
        let stats = renderer.glyph_atlas_stats();
        let atlas = renderer.atlas();
        // R8 mask plus RGBA8 color across all D2Array layers.
        let mask_layers = atlas.mask_texture.depth_or_array_layers() as usize;
        let color_layers = atlas.color_texture.depth_or_array_layers() as usize;
        let texture_bytes = atlas.mask_texture.width() as usize
            * atlas.mask_texture.height() as usize
            * mask_layers
            + atlas.color_texture.width() as usize
                * atlas.color_texture.height() as usize
                * 4
                * color_layers;
        let pair_bytes = std::mem::size_of::<(
            super::super::atlas::GlyphKey,
            super::super::atlas::AtlasEntry,
        )>();
        let limit = atlas.max_dimension as usize;
        let slots = (limit / config.cell_height_px as usize)
            * ((limit + 1) / (config.cell_width_px as usize + 1))
            * mask_layers;
        assert_eq!(
            stats.allocated_bytes,
            texture_bytes + stats.entry_count * pair_bytes
        );
        assert_eq!(
            stats.max_capacity_bytes,
            limit * limit * mask_layers * 5 + slots * pair_bytes
        );
        assert!(stats.allocated_bytes <= stats.max_capacity_bytes);
        println!("payload {label}: device_limit={limit} cells={}x{} pair_bytes={pair_bytes} texture_bytes={texture_bytes} {stats:?}", config.cell_width_px, config.cell_height_px);
    }

    #[test]
    fn tracked_payload_matches_textures_entries_clear_and_config_changes() {
        let config = dense_config();
        let mut renderer = NativeTerminalRenderer::new(config).unwrap();
        assert_payload(&renderer, "base");
        renderer
            .render_snapshot(&dense_snapshot(80, 25, 0, 1000), None)
            .unwrap();
        assert_payload(&renderer, "grown");
        renderer.atlas().clear();
        assert_eq!(renderer.glyph_atlas_stats().entry_count, 0);
        assert_payload(&renderer, "cleared");
        let small = dense_snapshot(2, 1, 11171, 1);
        for (label, updated) in [
            (
                "scale1",
                RendererConfig {
                    cell_width_px: 8,
                    cell_height_px: 16,
                    device_scale_factor: 1.0,
                    ..config
                },
            ),
            ("scale2", config),
        ] {
            renderer.update_config(updated).unwrap();
            assert_eq!(renderer.glyph_atlas_stats().entry_count, 0);
            assert_payload(&renderer, label);
            let frame = renderer.render_snapshot(&small, None).unwrap();
            let mut fresh = NativeTerminalRenderer::new(updated).unwrap();
            let reference = fresh.render_snapshot(&small, None).unwrap();
            assert!(reference
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] != 0));
            assert_eq!(frame.pixels, reference.pixels);
            assert_payload(&renderer, "repopulated");
            save_frame(label, &frame);
        }
    }

    #[test]
    fn last_frame_renders_new_glyph_when_only_history_fills_atlas() {
        // Given: exactly 992 resident covered wide keys, without requesting overflow.
        let config = dense_config();
        let mut warmed = NativeTerminalRenderer::new(config).expect("real GPU");
        for i in 0..992 {
            assert!(
                warmed
                    .atlas()
                    .get_or_insert(&hangul(i), false, false, true, &config, &warmed.gpu.queue)
                    .unwrap()
                    .is_some(),
                "prewarm {i}"
            );
        }
        assert_eq!(warmed.glyph_atlas_stats().entry_count, 992);
        let snapshot = dense_snapshot(2, 1, 11171, 1);
        let mut fresh = NativeTerminalRenderer::new(config).expect("reference GPU");
        let reference = fresh.render_snapshot(&snapshot, None).unwrap();
        assert_eq!(
            ink_origins(&reference, 2, 1),
            vec![0],
            "fresh reference ink"
        );
        // When: exactly one final render; no unrelated repaint is permitted.
        let final_frame = warmed.render_snapshot(&snapshot, None).unwrap();
        save_frame("history-final", &final_frame);
        save_frame("history-reference", &reference);
        // Then: the complete glyph-cell readback equals the independent fresh frame.
        assert_eq!(final_frame.pixels, reference.pixels);
    }

    #[test]
    fn row_cache_arc_fast_path_skips_rehash_flatten_and_gpu_uploads_and_handles_make_mut() {
        let config = dense_config();
        let mut renderer = NativeTerminalRenderer::new(config).expect("real GPU");
        let mut snapshot = dense_snapshot(40, 12, 0, 80);

        // Frame 1: builds all 12 rows, flattens once, uploads bg+glyph once.
        let frame1 = renderer.render_snapshot(&snapshot, None).unwrap();
        assert_eq!((frame1.rebuilt_row_count, frame1.reused_row_count), (12, 0));
        let flatten_after_1 = renderer.row_cache.flatten_count;
        let uploads_after_1 = renderer.vertex_buffers.upload_counts();

        // Frame 2: identical Arc rows -> 12 O(1) pointer fast-path hits, 0 flattens, 0 buffer uploads.
        let ptr_before = renderer.row_cache.ptr_fast_path_hits;
        let frame2 = renderer.render_snapshot(&snapshot, None).unwrap();
        assert_eq!((frame2.rebuilt_row_count, frame2.reused_row_count), (0, 12));
        assert_eq!(renderer.row_cache.ptr_fast_path_hits - ptr_before, 12);
        assert_eq!(renderer.row_cache.flatten_count, flatten_after_1);
        assert_eq!(renderer.vertex_buffers.upload_counts(), uploads_after_1);
        assert_eq!(frame2.pixels, frame1.pixels);

        // Frame 3: mutate a single row via Arc::make_mut -> 11 O(1) hits, 1 row rebuilt, pixels differ.
        Arc::make_mut(&mut snapshot.grid[5])[0].text = "Z".into();
        let ptr_before = renderer.row_cache.ptr_fast_path_hits;
        let frame3 = renderer.render_snapshot(&snapshot, None).unwrap();
        assert_eq!((frame3.rebuilt_row_count, frame3.reused_row_count), (1, 11));
        assert_eq!(renderer.row_cache.ptr_fast_path_hits - ptr_before, 11);
        assert_eq!(renderer.row_cache.flatten_count, flatten_after_1 + 1);
        assert_ne!(frame3.pixels, frame1.pixels);
    }

    #[test]
    fn shared_atlas_skips_live_glyph_scan_on_steady_state_dirty_frames() {
        let config = RendererConfig {
            cell_width_px: 16,
            cell_height_px: 28,
            ..dense_config()
        };
        let mut pane_a = shared_surface_renderer(config);
        let mut pane_b = shared_surface_renderer(config);
        let mut snapshot = dense_snapshot(40, 10, 0, 40);

        pane_a.render_snapshot(&snapshot, None).unwrap();
        pane_b.render_snapshot(&snapshot, None).unwrap();
        let records_after_warmup = pane_a.live_glyph_record_count;
        assert!(
            records_after_warmup >= 1,
            "initial shared-atlas population must record live glyphs"
        );

        // Mutate a row using glyphs already resident in the shared atlas.
        for i in 0..5 {
            let ch = if i % 2 == 0 { hangul(0) } else { hangul(1) };
            Arc::make_mut(&mut snapshot.grid[0])[0].text = ch.as_str().into();
            pane_a.render_snapshot(&snapshot, None).unwrap();
        }
        assert_eq!(
            pane_a.live_glyph_record_count, records_after_warmup,
            "steady-state dirty frames with already-cached glyphs must not rescan live glyphs under the shared mutex"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_row_cache_and_shared_atlas_dirty_frame() {
        let config = dense_config();
        let mut pane_a = shared_surface_renderer(config);
        let _pane_b = shared_surface_renderer(config);
        let mut snapshot = dense_snapshot(240, 80, 0, 64);
        pane_a.render_snapshot(&snapshot, None).unwrap();

        let iters = 100usize;
        let (atlas_arc, atlas_is_shared) = pane_a.atlas_handle();
        let mut atlas = atlas_arc.lock();
        let t0 = std::time::Instant::now();
        for i in 0..iters {
            let glyph = hangul((i % 32) as u32);
            Arc::make_mut(&mut snapshot.grid[0])[0].text = glyph.as_str().into();
            pane_a
                .prepare_frame_instances(&mut atlas, atlas_is_shared, &snapshot, None)
                .unwrap();
        }
        drop(atlas);
        let elapsed = t0.elapsed();
        println!(
            "10WH_BENCH row_cache_shared_dirty_frame grid=240x80 iters={} total_ms={:.2} per_iter_us={:.1} ptr_hits={} live_records={}",
            iters,
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 1_000_000.0 / iters as f64,
            pane_a.row_cache.ptr_fast_path_hits,
            pane_a.live_glyph_record_count
        );
    }
}
