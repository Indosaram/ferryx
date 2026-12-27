//! Owned Kitty image snapshots. No borrowed foreign handle survives capture.
use super::{
    error::NativeTerminalError,
    sys::{
        ffi::ghostty_terminal_get,
        kitty::*,
        types::{GhosttyTerminal, GHOSTTY_NO_VALUE},
    },
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Immutable straight-alpha RGBA pixels, shared across placements and frames.
#[derive(Debug, PartialEq, Eq)]
pub struct TerminalImage {
    pub id: u32,
    /// Process-unique libghostty generation, including across screens/terminals.
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePlacementSnapshot {
    pub image: Arc<TerminalImage>,
    pub placement_id: u32,
    pub z: i32,
    /// Signed viewport-relative cell origin; partially scrolled images are negative.
    pub viewport_col: i32,
    pub viewport_row: i32,
    pub offset_x: u32,
    pub offset_y: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// Source rectangle in original image pixels (x, y, width, height).
    pub source: [u32; 4],
    /// Grid-relative pixel rectangle (x, y, width, height) for placements whose
    /// aspect-preserved destination is not cell aligned, as unicode placeholder
    /// tiles are. Takes precedence over the cell-based geometry.
    pub dest_px: Option<[u32; 4]>,
}

/// A stored unicode-placeholder placement: its pixels and the grid it spans.
/// Its screen position lives in the placeholder cells, so it is resolved per
/// frame by `placeholders::resolve_placements`.
#[derive(Clone, Debug)]
pub struct VirtualPlacement {
    pub image: Arc<TerminalImage>,
    pub placement_id: u32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub z: i32,
}

#[derive(Default)]
pub struct ImageCapture {
    pub placements: Vec<ImagePlacementSnapshot>,
    pub virtuals: Vec<VirtualPlacement>,
}

#[derive(Default)]
pub struct ImageCache {
    images: HashMap<u32, Arc<TerminalImage>>,
}

struct IteratorGuard(PlacementIterator);
impl Drop for IteratorGuard {
    fn drop(&mut self) {
        // SAFETY: This independently owned iterator is freed exactly once.
        unsafe { ghostty_kitty_graphics_placement_iterator_free(self.0) }
    }
}

fn check(result: i32) -> Result<(), NativeTerminalError> {
    NativeTerminalError::from_c_result(result, "Kitty graphics snapshot")
}

/// Whether the terminal's Kitty storage has ever held an image. The storage generation is 0
/// until a program first sends, places or deletes an image, so a terminal that never used Kitty
/// graphics answers `false` without touching the storage.
pub(crate) fn kitty_storage_in_use(terminal: GhosttyTerminal) -> Result<bool, NativeTerminalError> {
    let mut graphics: Graphics = std::ptr::null_mut();
    // SAFETY: The caller holds the live terminal exclusively; the out pointer has the exact
    // header-documented type and the handle does not escape this call.
    let result = unsafe {
        ghostty_terminal_get(terminal, GRAPHICS, (&mut graphics as *mut Graphics).cast())
    };
    if result == GHOSTTY_NO_VALUE {
        return Ok(false);
    }
    check(result)?;
    let mut generation = 0u64;
    // SAFETY: `graphics` was just read from the live terminal; the output is a u64.
    check(unsafe {
        ghostty_kitty_graphics_get(graphics, GENERATION, (&mut generation as *mut u64).cast())
    })?;
    Ok(generation != 0)
}

// These query wrappers remain private: callers pair each C key with its exact
// header-documented initialized output type. All handles are capture-local.
unsafe fn image_get<T: Default>(image: Image, key: i32) -> Result<T, NativeTerminalError> {
    let mut out = T::default();
    check(unsafe { ghostty_kitty_graphics_image_get(image, key, (&mut out as *mut T).cast()) })?;
    Ok(out)
}
unsafe fn placement_get<T: Default>(
    iter: PlacementIterator,
    key: i32,
) -> Result<T, NativeTerminalError> {
    let mut out = T::default();
    check(unsafe { ghostty_kitty_graphics_placement_get(iter, key, (&mut out as *mut T).cast()) })?;
    Ok(out)
}

impl ImageCache {
    /// # Safety
    ///
    /// The terminal must be live, and nothing else may use it until this returns.
    pub(crate) unsafe fn capture(
        &mut self,
        terminal: GhosttyTerminal,
    ) -> Result<ImageCapture, NativeTerminalError> {
        let mut capture = ImageCapture::default();
        let mut graphics: Graphics = std::ptr::null_mut();
        // SAFETY: Terminal is exclusively accessed for this capture. Each output
        // has the exact C ABI type and borrowed handles never escape this scope.
        let result = unsafe {
            ghostty_terminal_get(terminal, GRAPHICS, (&mut graphics as *mut Graphics).cast())
        };
        if result == GHOSTTY_NO_VALUE {
            self.images.clear();
            return Ok(capture);
        }
        check(result)?;
        let mut generation = 0u64;
        check(unsafe {
            ghostty_kitty_graphics_get(graphics, GENERATION, (&mut generation as *mut u64).cast())
        })?;
        if generation == 0 {
            self.images.clear();
            return Ok(capture);
        }
        let mut iter = std::ptr::null_mut();
        check(unsafe {
            ghostty_kitty_graphics_placement_iterator_new(std::ptr::null(), &mut iter)
        })?;
        let guard = IteratorGuard(iter);
        check(unsafe {
            ghostty_kitty_graphics_get(
                graphics,
                PLACEMENT_ITERATOR,
                (&mut iter as *mut PlacementIterator).cast(),
            )
        })?;
        let mut placements = Vec::new();
        let mut retained = HashSet::new();
        while NativeTerminalError::decode_c_bool(
            unsafe { ghostty_kitty_graphics_placement_next(guard.0) },
            "kitty placement next",
        )? {
            let id: u32 = unsafe { placement_get(iter, PLACEMENT_IMAGE_ID)? };
            let raw_image = unsafe { ghostty_kitty_graphics_image(graphics, id) };
            if raw_image.is_null() {
                continue;
            }
            retained.insert(id);
            // The storage generation does not move when an animation advances a frame, so the
            // per-image generation is read on every capture; it is what changes per frame.
            let image_generation: u64 = unsafe { image_get(raw_image, IMAGE_GENERATION)? };
            if self
                .images
                .get(&id)
                .is_none_or(|i| i.generation != image_generation)
            {
                let width: u32 = unsafe { image_get(raw_image, IMAGE_WIDTH)? };
                let height: u32 = unsafe { image_get(raw_image, IMAGE_HEIGHT)? };
                let format: i32 = unsafe { image_get(raw_image, IMAGE_FORMAT)? };
                let len: usize = unsafe { image_get(raw_image, IMAGE_LEN)? };
                let mut ptr: *const u8 = std::ptr::null();
                let result = unsafe {
                    ghostty_kitty_graphics_image_get(
                        raw_image,
                        IMAGE_DATA,
                        (&mut ptr as *mut *const u8).cast(),
                    )
                };
                if result == GHOSTTY_NO_VALUE {
                    self.images.remove(&id);
                    continue;
                }
                check(result)?;
                let channels = match format {
                    0 => 3,
                    1 => 4,
                    3 => 2,
                    4 => 1,
                    _ => return Err(NativeTerminalError::ForeignErrorCode(format)),
                };
                let pixels = (width as usize)
                    .checked_mul(height as usize)
                    .ok_or(NativeTerminalError::LimitExceeded)?;
                if ptr.is_null() || pixels == 0 || pixels.checked_mul(channels) != Some(len) {
                    return Err(NativeTerminalError::InvalidValue(
                        "Invalid Kitty image payload dimensions".into(),
                    ));
                }
                // Too large to expand is a resource limit, not corruption. Propagating an
                // error here aborts the whole snapshot, so one oversized image would blank
                // every text frame in the pane. Drop just this image, as the no-value branch
                // above already does, and keep rendering.
                if pixels > super::png_decoder::IMAGE_LIMIT / 4 {
                    self.images.remove(&id);
                    continue;
                }
                // SAFETY: Validated non-null decoded foreign buffer and exact
                // format length; copied before any mutating terminal call.
                let data = unsafe { std::slice::from_raw_parts(ptr, len) };
                let rgba = match channels {
                    4 => data.to_vec(),
                    3 => data
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .flat_map(|p| [p[0], p[1], p[2], 255])
                        .collect(),
                    2 => data
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .flat_map(|p| [p[0], p[0], p[0], p[1]])
                        .collect(),
                    _ => data.iter().flat_map(|&p| [p, p, p, 255]).collect(),
                };
                self.images.insert(
                    id,
                    Arc::new(TerminalImage {
                        id,
                        generation: image_generation,
                        width,
                        height,
                        rgba,
                    }),
                );
            }
            let is_virtual = NativeTerminalError::decode_c_bool(
                unsafe { placement_get(iter, PLACEMENT_IS_VIRTUAL)? },
                "kitty virtual placement",
            )?;
            let mut info = RenderInfo {
                size: std::mem::size_of::<RenderInfo>(),
                ..Default::default()
            };
            check(unsafe {
                ghostty_kitty_graphics_placement_render_info(iter, raw_image, terminal, &mut info)
            })?;
            let Some(image) = self.images.get(&id) else {
                continue;
            };
            if is_virtual {
                capture.virtuals.push(VirtualPlacement {
                    image: Arc::clone(image),
                    placement_id: unsafe { placement_get(iter, PLACEMENT_ID)? },
                    grid_cols: info.grid_cols,
                    grid_rows: info.grid_rows,
                    z: unsafe { placement_get(iter, PLACEMENT_Z)? },
                });
                continue;
            }
            if !NativeTerminalError::decode_c_bool(info.viewport_visible, "kitty viewport visible")?
            {
                continue;
            }
            placements.push(ImagePlacementSnapshot {
                image: Arc::clone(image),
                placement_id: unsafe { placement_get(iter, PLACEMENT_ID)? },
                z: unsafe { placement_get(iter, PLACEMENT_Z)? },
                viewport_col: info.viewport_col,
                viewport_row: info.viewport_row,
                offset_x: unsafe { placement_get(iter, PLACEMENT_X_OFFSET)? },
                offset_y: unsafe { placement_get(iter, PLACEMENT_Y_OFFSET)? },
                pixel_width: info.pixel_width,
                pixel_height: info.pixel_height,
                source: [
                    info.source_x,
                    info.source_y,
                    info.source_width,
                    info.source_height,
                ],
                dest_px: None,
            });
        }
        self.images.retain(|id, _| retained.contains(id));
        placements.sort_by_key(|p| (p.z, p.image.id, p.placement_id));
        capture.placements = placements;
        Ok(capture)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NativeTerminal, TerminalEngine};

    #[test]
    fn kitty_snapshots_share_pixels_and_outlive_replacement_and_terminal() {
        let mut terminal = NativeTerminal::new(8, 6).unwrap();
        terminal.resize(8, 6, 8, 8).unwrap();
        terminal
            .feed(b"\x1b_Ga=T,f=24,s=1,v=1,i=1,p=1,c=1,r=1,C=1;/wAA\x1b\\")
            .unwrap();
        let first = terminal.render_snapshot().unwrap();
        terminal.feed(b"text").unwrap();
        let second = terminal.render_snapshot().unwrap();
        assert!(Arc::ptr_eq(&first.images[0].image, &second.images[0].image));
        terminal
            .feed(b"\x1b_Ga=p,i=1,p=2,c=1,r=1,C=1\x1b\\")
            .unwrap();
        let placements = terminal.render_snapshot().unwrap();
        assert_eq!(placements.images.len(), 2);
        assert!(Arc::ptr_eq(
            &placements.images[0].image,
            &placements.images[1].image
        ));
        terminal
            .feed(b"\x1b_Ga=T,f=24,s=1,v=1,i=1,p=1,c=1,r=1,C=1;AAD/\x1b\\")
            .unwrap();
        let replaced = terminal.render_snapshot().unwrap();
        assert_ne!(
            first.images[0].image.generation,
            replaced.images[0].image.generation
        );
        drop(terminal);
        assert_eq!(first.images[0].image.rgba, [255, 0, 0, 255]);
        assert_eq!(replaced.images[0].image.rgba, [0, 0, 255, 255]);
        assert!(serde_json::to_value(&first)
            .unwrap()
            .get("images")
            .is_none());
    }

    #[test]
    fn kitty_query_and_png_failure_remain_protocol_responses() {
        let mut terminal = NativeTerminal::new(8, 6).unwrap();
        terminal.resize(8, 6, 8, 8).unwrap();
        terminal
            .feed(b"\x1b_Ga=q,f=24,s=1,v=1,i=12;/wAA\x1b\\")
            .unwrap();
        let replies: Vec<u8> = terminal
            .buffered_pty_writes()
            .iter()
            .flat_map(|r| r.data.iter().copied())
            .collect();
        assert!(replies.windows(7).any(|w| w == b"i=12;OK"));
        terminal
            .feed(b"\x1b_Ga=T,f=100,i=13;bm90IGEgcG5n\x1b\\")
            .unwrap();
        assert!(terminal.render_snapshot().unwrap().images.is_empty());
    }
}
