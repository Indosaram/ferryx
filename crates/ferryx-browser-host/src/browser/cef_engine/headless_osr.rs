//! Frames of a headless engine: one started with no Ferryx window ([`super::HEADLESS_PARENT`]),
//! on any OS, whose tabs paint off screen.
//!
//! The engine paints each tab into a shared-memory file (see the protocol's `osr` module) and
//! names each painted slot in an `OsrFrame` line. Nothing here is shown on screen: each frame's
//! damaged rows are read out of the file into the tab's own copy of the page, and the slot goes
//! straight back to the engine. Whoever started the engine (its event sink also receives the
//! `OsrFrame`) takes the latest page with [`frame`].
//!
//! The file is read with positioned reads, not mapped: a shared mapping's writes are visible to
//! reads of the same file on Linux, macOS and Windows alike, and no unsafe code is needed.

use ferryx_browser_engine_protocol::osr::{
    bounding_box, normalize, BufferLayout, BYTES_PER_PIXEL, MAX_SIDE,
};
use ferryx_browser_engine_protocol::Rect;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::File;
use std::sync::{Arc, LazyLock};

/// The latest page of a headless tab: 32-bit BGRA, `width * 4` bytes per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Counts the frames read into this copy, from 1; a new buffer (resize) does not reset it.
    pub sequence: u64,
    pub bgra: Arc<Vec<u8>>,
}

struct Surface {
    generation: u32,
    layout: BufferLayout,
    file: File,
    frame: Frame,
    /// Reusable buffer for `read_at` of damaged rows so steady-state frames avoid multi-MiB
    /// allocations.
    scratch: Vec<u8>,
}

static SURFACES: LazyLock<Mutex<HashMap<String, Arc<Mutex<Surface>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The layout an `OsrBuffer` announces, refused unless every frame fits: sides within
/// [`MAX_SIDE`], a stride that holds a row and is no wider than the widest row, and the whole
/// file within `i32::MAX` bytes (the `wl_shm` limit the Wayland path enforces too). Checked
/// before anything is opened or allocated.
pub fn checked_layout(
    width: u32,
    height: u32,
    stride: u32,
    slots: u32,
) -> std::io::Result<BufferLayout> {
    let refused = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unusable off-screen frame buffer layout",
        )
    };
    if stride > MAX_SIDE * BYTES_PER_PIXEL {
        return Err(refused());
    }
    let layout = BufferLayout::checked(width, height, stride, slots).ok_or_else(refused)?;
    let total = (layout.stride as usize)
        .checked_mul(layout.height as usize)
        .and_then(|slot| slot.checked_mul(layout.slots as usize))
        .ok_or_else(refused)?;
    if total > i32::MAX as usize {
        return Err(refused());
    }
    Ok(layout)
}

/// The engine announced a new buffer for `tab`: checks its layout, opens it, then unlinks it so
/// it goes with the last handle. The page copy restarts at the new size.
#[allow(clippy::too_many_arguments)]
pub fn set_buffer(
    tab: &str,
    generation: u32,
    width: u32,
    height: u32,
    stride: u32,
    slots: u32,
    path: &str,
) -> std::io::Result<()> {
    let layout = checked_layout(width, height, stride, slots)?;
    let file = File::open(path)?;
    // Windows keeps a file another process has mapped; the engine deletes it with the buffer.
    if let Err(error) = std::fs::remove_file(path) {
        tracing::debug!(%tab, %error, "could not unlink an off-screen frame buffer");
    }
    if file.metadata()?.len() < layout.total_len() as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame buffer is shorter than its layout",
        ));
    }
    let bgra = Arc::new(vec![0; layout.width as usize * layout.height as usize * 4]);
    let old = {
        let mut surfaces = SURFACES.lock();
        let sequence = surfaces
            .get(tab)
            .map_or(0, |surface| surface.lock().frame.sequence);
        let frame = Frame {
            width: layout.width,
            height: layout.height,
            sequence,
            bgra,
        };
        surfaces.insert(
            tab.to_string(),
            Arc::new(Mutex::new(Surface {
                generation,
                layout,
                file,
                frame,
                scratch: Vec::new(),
            })),
        )
    };
    drop(old);
    Ok(())
}

/// Reads frame `slot` of buffer `generation` (damage `damage`) into the tab's page copy.
/// False when the tab has no such buffer or the read failed; either way the caller hands the
/// slot back.
pub fn present(tab: &str, generation: u32, slot: u32, damage: &[Rect]) -> bool {
    let surface = {
        let surfaces = SURFACES.lock();
        let entry = surfaces.get(tab).cloned();
        entry
    };
    let Some(surface) = surface else {
        return false;
    };
    let mut surface = surface.lock();
    if surface.generation != generation {
        return false;
    }
    match surface.read(slot, damage) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%tab, %error, "could not read an off-screen frame");
            false
        }
    }
}

impl Surface {
    fn read(&mut self, slot: u32, damage: &[Rect]) -> std::io::Result<()> {
        let layout = self.layout;
        let slot_offset = layout
            .slot_offset(slot)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no such slot"))?;
        let rects = normalize(damage, layout.width, layout.height);
        if let Some(band) = bounding_box(&rects) {
            // One read of the damaged rows into the reusable scratch buffer, then each rectangle's
            // part of them into the copy.
            let stride = layout.stride as usize;
            let need = band.height as usize * stride;
            if self.scratch.len() < need {
                self.scratch.resize(need, 0);
            }
            let rows = &mut self.scratch[..need];
            read_at(
                &self.file,
                rows,
                (slot_offset + band.y as usize * stride) as u64,
            )?;
            let target = Arc::make_mut(&mut self.frame.bgra);
            copy_rects(
                target.as_mut_slice(),
                layout.width as usize * 4,
                rows,
                stride,
                band.y,
                &rects,
            );
        }
        self.frame.sequence += 1;
        Ok(())
    }
}

/// Copies `rects` out of `rows` (the frame's rows from `first_row` on, `source_stride` apart)
/// into `target` (whole frame, `target_stride` apart).
fn copy_rects(
    target: &mut [u8],
    target_stride: usize,
    rows: &[u8],
    source_stride: usize,
    first_row: i32,
    rects: &[Rect],
) {
    for rect in rects {
        let (x, bytes) = (rect.x as usize * 4, rect.width as usize * 4);
        for row in rect.y..rect.y + rect.height {
            let from = (row - first_row) as usize * source_stride + x;
            let to = row as usize * target_stride + x;
            if let (Some(source), Some(target)) =
                (rows.get(from..from + bytes), target.get_mut(to..to + bytes))
            {
                target.copy_from_slice(source);
            }
        }
    }
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        match std::os::windows::fs::FileExt::seek_read(file, buf, offset)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            read => {
                buf = &mut buf[read..];
                offset += read as u64;
            }
        }
    }
    Ok(())
}

/// The latest page of `tab`, once a frame was read. Clones only the `Arc` pointer under
/// `SURFACES.lock()` rather than copying megabytes of pixel data.
pub fn frame(tab: &str) -> Option<Frame> {
    let surface = {
        let surfaces = SURFACES.lock();
        let entry = surfaces.get(tab).cloned();
        entry
    }?;
    let surface = surface.lock();
    let frame = (surface.frame.sequence > 0).then(|| surface.frame.clone());
    frame
}

/// The sequence number of `tab`'s latest painted frame, without cloning or touching pixel data.
pub fn frame_sequence(tab: &str) -> Option<u64> {
    let surface = {
        let surfaces = SURFACES.lock();
        surfaces.get(tab).cloned()
    }?;
    let surface = surface.lock();
    (surface.frame.sequence > 0).then_some(surface.frame.sequence)
}

/// The tab closed: its buffer goes.
pub fn forget(tab: &str) {
    let removed = {
        let mut surfaces = SURFACES.lock();
        let entry = surfaces.remove(tab);
        entry
    };
    drop(removed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn r(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// A buffer file whose every byte of slot `n` is `n + 1`, as the engine would leave it.
    fn buffer_file(dir: &std::path::Path, layout: BufferLayout) -> std::path::PathBuf {
        let path = dir.join("ferryx-osr-test");
        let mut file = File::create(&path).expect("create");
        for slot in 0..layout.slots {
            file.write_all(&vec![slot as u8 + 1; layout.slot_len()])
                .expect("write");
        }
        path
    }

    #[test]
    fn frames_copy_only_their_damage_and_need_a_known_buffer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = BufferLayout::new(4, 3, 2).expect("layout");
        let path = buffer_file(dir.path(), layout);
        let tab = "headless-osr-damage";
        set_buffer(
            tab,
            7,
            layout.width,
            layout.height,
            layout.stride,
            layout.slots,
            path.to_str().expect("utf-8"),
        )
        .expect("set_buffer");
        assert!(
            !path.exists() || cfg!(windows),
            "the announced file is unlinked"
        );
        assert_eq!(frame(tab), None, "no frame read yet");

        // Another generation's frame, or no buffer at all, is refused.
        assert!(!present(tab, 6, 0, &[layout.full_rect()]));
        assert!(!present("headless-osr-none", 7, 0, &[layout.full_rect()]));
        // A slot outside the buffer is refused.
        assert!(!present(tab, 7, 2, &[layout.full_rect()]));

        assert!(present(tab, 7, 1, &[r(1, 1, 2, 1)]));
        let shown = frame(tab).expect("frame");
        assert_eq!((shown.width, shown.height, shown.sequence), (4, 3, 1));
        for y in 0..3 {
            for x in 0..4 {
                let expected = if y == 1 && (1..3).contains(&x) { 2 } else { 0 };
                assert_eq!(shown.bgra[y * 16 + x * 4], expected, "pixel {x},{y}");
            }
        }
        // A full frame from slot 0 replaces everything.
        assert!(present(tab, 7, 0, &[layout.full_rect()]));
        let shown = frame(tab).expect("frame");
        assert_eq!(shown.sequence, 2);
        assert!(shown.bgra.iter().all(|byte| *byte == 1));

        forget(tab);
        assert_eq!(frame(tab), None);
    }

    #[test]
    fn a_buffer_shorter_than_its_layout_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = buffer_file(dir.path(), BufferLayout::new(4, 3, 1).expect("layout"));
        let layout = BufferLayout::new(4, 3, 3).expect("layout");
        let path = path.to_str().expect("utf-8");
        assert!(set_buffer(
            "headless-osr-short",
            1,
            layout.width,
            layout.height,
            layout.stride,
            layout.slots,
            path
        )
        .is_err());
        assert_eq!(frame("headless-osr-short"), None);
    }

    #[test]
    fn impossible_layouts_are_refused_before_the_file_is_touched() {
        // No such file: a refusal must come from the layout check (InvalidInput), not the open.
        let missing = "/nonexistent/ferryx-osr-headless-missing";
        let refused = |width, height, stride, slots| {
            set_buffer("headless-osr-bad", 1, width, height, stride, slots, missing)
                .map_err(|error| error.kind())
        };
        // A stride of 2^31 bytes per row.
        assert_eq!(
            refused(800, 600, 1 << 31, 3),
            Err(std::io::ErrorKind::InvalidInput)
        );
        // Taller than any frame the engine paints.
        assert_eq!(
            refused(800, MAX_SIDE + 1, 800 * 4, 3),
            Err(std::io::ErrorKind::InvalidInput)
        );
        // Each side allowed, but three slots past i32::MAX bytes together.
        assert_eq!(
            refused(MAX_SIDE, MAX_SIDE, MAX_SIDE * 4, 3),
            Err(std::io::ErrorKind::InvalidInput)
        );
        // A stride shorter than a row, or not whole pixels.
        assert_eq!(
            refused(800, 600, 799 * 4, 3),
            Err(std::io::ErrorKind::InvalidInput)
        );
        assert_eq!(
            refused(800, 600, 800 * 4 + 2, 3),
            Err(std::io::ErrorKind::InvalidInput)
        );
        // A sane layout gets as far as opening the (missing) file.
        assert_eq!(
            refused(800, 600, 800 * 4, 3),
            Err(std::io::ErrorKind::NotFound)
        );
        assert_eq!(frame("headless-osr-bad"), None);
    }

    #[test]
    fn damage_rows_land_at_their_own_rows() {
        let mut target = vec![0u8; 2 * 3 * 4];
        // Rows 1..3 of a 2-pixel-wide frame with a 12-byte (padded) stride.
        let rows: Vec<u8> = (0..24).map(|i| i as u8 + 1).collect();
        copy_rects(&mut target, 8, &rows, 12, 1, &[r(0, 1, 2, 2)]);
        assert_eq!(&target[0..8], &[0; 8]);
        assert_eq!(&target[8..16], &rows[0..8]);
        assert_eq!(&target[16..24], &rows[12..20]);
    }

    #[test]
    fn frame_shares_arc_and_present_preserves_held_snapshots_via_cow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = BufferLayout::new(4, 3, 2).expect("layout");
        let path = buffer_file(dir.path(), layout);
        let tab = "headless-osr-arc-cow";
        set_buffer(
            tab,
            1,
            layout.width,
            layout.height,
            layout.stride,
            layout.slots,
            path.to_str().expect("utf-8"),
        )
        .expect("set_buffer");

        assert!(present(tab, 1, 1, &[layout.full_rect()]));
        let snap1 = frame(tab).expect("snap1");
        let snap2 = frame(tab).expect("snap2");
        assert!(
            Arc::ptr_eq(&snap1.bgra, &snap2.bgra),
            "repeated frame() calls must be O(1) Arc clones"
        );
        assert!(snap1.bgra.iter().all(|b| *b == 2));

        // Presenting while a caller holds snap1 must copy-on-write without mutating snap1.
        assert!(present(tab, 1, 0, &[layout.full_rect()]));
        let snap3 = frame(tab).expect("snap3");
        assert!(snap1.bgra.iter().all(|b| *b == 2));
        assert!(snap3.bgra.iter().all(|b| *b == 1));
        assert!(!Arc::ptr_eq(&snap1.bgra, &snap3.bgra));

        // Resize preserves sequence number.
        let layout2 = BufferLayout::new(2, 2, 1).expect("layout2");
        let path2 = buffer_file(dir.path(), layout2);
        set_buffer(
            tab,
            2,
            layout2.width,
            layout2.height,
            layout2.stride,
            layout2.slots,
            path2.to_str().expect("utf-8"),
        )
        .expect("resize");
        assert!(present(tab, 2, 0, &[layout2.full_rect()]));
        let resized = frame(tab).expect("resized");
        assert_eq!((resized.width, resized.height, resized.sequence), (2, 2, 3));

        forget(tab);
        assert_eq!(frame(tab), None);
    }

    #[test]
    fn frame_shares_arc_zero_copy_and_sequence_increments_monotonically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = BufferLayout::new(4, 3, 2).expect("layout");
        let path = buffer_file(dir.path(), layout);
        let tab = "headless-osr-arc-seq";
        set_buffer(
            tab,
            1,
            layout.width,
            layout.height,
            layout.stride,
            layout.slots,
            path.to_str().expect("utf-8"),
        )
        .expect("set_buffer");

        assert_eq!(frame_sequence(tab), None, "no frame painted yet");

        // First paint: sequence becomes 1 and repeated frame() calls share the exact Arc allocation.
        assert!(present(tab, 1, 0, &[layout.full_rect()]));
        assert_eq!(frame_sequence(tab), Some(1));
        let f1a = frame(tab).expect("frame 1a");
        let f1b = frame(tab).expect("frame 1b");
        assert!(
            Arc::ptr_eq(&f1a.bgra, &f1b.bgra),
            "frame() must share Arc<Vec<u8>> without cloning pixel data"
        );
        assert!(f1a.bgra.iter().all(|byte| *byte == 1));

        // Second paint while f1a/f1b are still held: copy-on-write isolates the in-flight snapshot.
        assert!(present(tab, 1, 1, &[layout.full_rect()]));
        assert_eq!(frame_sequence(tab), Some(2));
        let f2 = frame(tab).expect("frame 2");
        assert_eq!(f2.sequence, 2);
        assert!(
            !Arc::ptr_eq(&f1a.bgra, &f2.bgra),
            "present() must copy-on-write when readers still hold the prior Arc"
        );
        assert!(
            f1a.bgra.iter().all(|byte| *byte == 1),
            "prior snapshot remains untouched"
        );
        assert!(f2.bgra.iter().all(|byte| *byte == 2));

        // Dropping all external handles allows in-place mutation on the next present.
        drop(f1a);
        drop(f1b);
        drop(f2);
        assert!(present(tab, 1, 0, &[layout.full_rect()]));
        assert_eq!(frame_sequence(tab), Some(3));
        let f3 = frame(tab).expect("frame 3");
        assert_eq!(f3.sequence, 3);
        assert!(f3.bgra.iter().all(|byte| *byte == 1));

        forget(tab);
        assert_eq!(frame_sequence(tab), None);
    }

    #[test]
    fn independent_tabs_present_concurrently_without_interfering() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = BufferLayout::new(16, 16, 2).expect("layout");
        let tab_a = "headless-osr-concurrent-a";
        let tab_b = "headless-osr-concurrent-b";
        let path_a = dir.path().join("buf-a");
        let path_b = dir.path().join("buf-b");
        std::fs::write(&path_a, vec![0x11u8; layout.total_len()]).expect("write a");
        std::fs::write(&path_b, vec![0x22u8; layout.total_len()]).expect("write b");

        set_buffer(
            tab_a,
            1,
            layout.width,
            layout.height,
            layout.stride,
            layout.slots,
            path_a.to_str().expect("utf-8"),
        )
        .expect("set_buffer a");
        set_buffer(
            tab_b,
            1,
            layout.width,
            layout.height,
            layout.stride,
            layout.slots,
            path_b.to_str().expect("utf-8"),
        )
        .expect("set_buffer b");

        std::thread::scope(|s| {
            let full = layout.full_rect();
            s.spawn(move || {
                for _ in 0..20 {
                    assert!(present(tab_a, 1, 0, &[full]));
                    let f = frame(tab_a).expect("frame a");
                    assert!(f.bgra.iter().all(|b| *b == 0x11));
                }
            });
            s.spawn(move || {
                for _ in 0..20 {
                    assert!(present(tab_b, 1, 1, &[full]));
                    let f = frame(tab_b).expect("frame b");
                    assert!(f.bgra.iter().all(|b| *b == 0x22));
                }
            });
        });

        assert_eq!(frame(tab_a).expect("a").sequence, 20);
        assert_eq!(frame(tab_b).expect("b").sequence, 20);
        forget(tab_a);
        forget(tab_b);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_headless_osr_10pct_dirty_frames() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = BufferLayout::new(1920, 1080, 2).expect("layout");
        let path = buffer_file(dir.path(), layout);
        let tab = "headless-osr-bench-10pct";
        set_buffer(
            tab,
            1,
            layout.width,
            layout.height,
            layout.stride,
            layout.slots,
            path.to_str().expect("utf-8"),
        )
        .expect("set_buffer");

        let dirty = [r(0, 0, 1920, 108)];
        let frames = 60usize;
        let start = std::time::Instant::now();
        for i in 0..frames {
            assert!(present(tab, 1, (i % 2) as u32, &dirty));
            let f = frame(tab).expect("frame");
            assert_eq!(f.sequence, (i + 1) as u64);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
        forget(tab);
        println!(
            "10WH_BENCH headless_osr_present_10pct frames={frames} elapsed_ms={elapsed_ms:.3}"
        );
    }
}
