//! Process-wide PNG decoder. Output ownership transfers using Ghostty's allocator,
//! never Rust's allocator, exactly as required by GhosttySysDecodePngFn.
use super::{
    error::NativeTerminalError,
    sys::{kitty, types::GhosttyAllocator},
};
use std::{ffi::c_void, io::Cursor, sync::OnceLock};

pub const IMAGE_LIMIT: usize = 64 * 1024 * 1024;

pub fn install() -> Result<(), NativeTerminalError> {
    static RESULT: OnceLock<i32> = OnceLock::new();
    let result = *RESULT.get_or_init(|| {
        // SAFETY: Static callback, installed once before any terminal is created.
        unsafe { kitty::ghostty_sys_set(kitty::DECODE_PNG, decode_png as *const c_void) }
    });
    NativeTerminalError::from_c_result(result, "ghostty_sys_set(DecodePng)")
}

fn decode(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_limits(png::Limits { bytes: IMAGE_LIMIT });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    let len = (info.width as usize)
        .checked_mul(info.height as usize)?
        .checked_mul(4)?;
    if len == 0 || len > IMAGE_LIMIT {
        return None;
    }
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    let source = &pixels[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => source.to_vec(),
        png::ColorType::Rgb => source
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => source
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => source.iter().flat_map(|&p| [p, p, p, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some((info.width, info.height, rgba))
}

/// A PNG of `data` whose longer edge is `max_edge` pixels. `None` when `data` is not a PNG this
/// decoder accepts or is no larger than that.
pub fn png_thumbnail(data: &[u8], max_edge: u32) -> Option<Vec<u8>> {
    let (width, height, rgba) = decode(data)?;
    let longest = width.max(height);
    if longest <= max_edge {
        return None;
    }
    let scaled = |edge: u32| (u64::from(edge) * u64::from(max_edge) / u64::from(longest)).max(1);
    let (out_width, out_height) = (scaled(width), scaled(height));
    let span = |index: u64, out: u64, edge: u32| {
        let start = index * u64::from(edge) / out;
        let end = (index + 1) * u64::from(edge) / out;
        start as usize..end.max(start + 1) as usize
    };
    let mut pixels = Vec::with_capacity((out_width * out_height * 4) as usize);
    for y in 0..out_height {
        for x in 0..out_width {
            // Colours are weighted by alpha, so transparent pixels do not darken the edges.
            let (mut sums, mut count) = ([0u64; 4], 0u64);
            for row in span(y, out_height, height) {
                for column in span(x, out_width, width) {
                    let at = (row * width as usize + column) * 4;
                    let alpha = u64::from(rgba[at + 3]);
                    for channel in 0..3 {
                        sums[channel] += u64::from(rgba[at + channel]) * alpha;
                    }
                    sums[3] += alpha;
                    count += 1;
                }
            }
            let weight = sums[3].max(1);
            pixels.extend(sums[..3].iter().map(|sum| (sum / weight) as u8));
            pixels.push((sums[3] / count) as u8);
        }
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, out_width as u32, out_height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&pixels).ok()?;
    writer.finish().ok()?;
    Some(out)
}

unsafe extern "C" fn decode_png(
    _userdata: *mut c_void,
    allocator: *const GhosttyAllocator,
    data: *const u8,
    len: usize,
    out: *mut kitty::SysImage,
) -> bool {
    if data.is_null() || out.is_null() || len == 0 || len > IMAGE_LIMIT {
        return false;
    }
    // No Rust unwind may cross the C boundary. Malformed PNG is a protocol error.
    let decoded = std::panic::catch_unwind(|| {
        // SAFETY: Ghostty borrows a live input buffer for the callback duration.
        decode(unsafe { std::slice::from_raw_parts(data, len) })
    });
    let Ok(Some((width, height, rgba))) = decoded else {
        return false;
    };
    // SAFETY: The supplied allocator is valid during the callback. Ghostty takes
    // ownership on success and frees through this same allocator.
    let buffer = unsafe { kitty::ghostty_alloc(allocator, rgba.len()) }.cast::<u8>();
    if buffer.is_null() {
        return false;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(rgba.as_ptr(), buffer, rgba.len());
        out.write(kitty::SysImage {
            width,
            height,
            data: buffer,
            data_len: rgba.len(),
        });
    }
    true
}
