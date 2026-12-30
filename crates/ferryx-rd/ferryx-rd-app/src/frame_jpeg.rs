//! Converts decoded NV12 frames into JPEG images for presenters that cannot show NV12.

use std::io::Cursor;

use ferryx_rd_decode::Nv12Frame;
use image::{codecs::jpeg::JpegEncoder, ColorType};

/// Reusable scratch buffers for NV12 -> JPEG presentation, eliminating
/// per-frame 24.88 MB (at 4K) RGB8 + JPEG output heap allocations.
#[derive(Default)]
pub struct Nv12JpegEncoder {
    rgb: Vec<u8>,
    jpeg: Vec<u8>,
}

impl Nv12JpegEncoder {
    /// Encodes `frame` into the internal reusable JPEG buffer and returns a
    /// slice borrowing the encoded bytes.
    pub fn encode(&mut self, frame: &Nv12Frame, quality: u8) -> Result<&[u8], String> {
        nv12_frame_to_jpeg_into(frame, quality, &mut self.rgb, &mut self.jpeg)?;
        Ok(&self.jpeg)
    }

    /// Current capacity of the reusable RGB scratch buffer (bytes).
    pub fn rgb_capacity(&self) -> usize {
        self.rgb.capacity()
    }
}

/// Converts a strided NV12 frame into `rgb` (packed RGB8), reusing its backing
/// allocation across frames. Odd dimensions are allowed: the last odd
/// row/column reuses the chroma sample of its pair. Returns `None` when a plane
/// is shorter than its declared stride and dimensions require.
pub fn nv12_frame_to_rgb_into(frame: &Nv12Frame, rgb: &mut Vec<u8>) -> Option<()> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let chroma_w = w.div_ceil(2) * 2;
    let chroma_h = h.div_ceil(2);
    if frame.y_stride < w
        || frame.uv_stride < chroma_w
        || frame.y_plane.len() < frame.y_stride.checked_mul(h - 1)?.checked_add(w)?
        || frame.uv_plane.len()
            < frame
                .uv_stride
                .checked_mul(chroma_h - 1)?
                .checked_add(chroma_w)?
    {
        return None;
    }
    let needed = w.checked_mul(h)?.checked_mul(3)?;
    rgb.resize(needed, 0);
    let pairs = w / 2;
    let has_odd = (w & 1) != 0;
    let row_bytes = w * 3;

    for y in 0..h {
        let y_row = &frame.y_plane[y * frame.y_stride..y * frame.y_stride + w];
        let uv_row = &frame.uv_plane[(y / 2) * frame.uv_stride..];
        let dst_row = &mut rgb[y * row_bytes..(y + 1) * row_bytes];
        for p in 0..pairs {
            let x = p * 2;
            let u = i32::from(uv_row[x]) - 128;
            let v = i32::from(uv_row[x + 1]) - 128;
            let r_off = 1613 * v + 512;
            let g_off = -192 * u - 479 * v + 512;
            let b_off = 1900 * u + 512;

            let y0 = i32::from(y_row[x]) << 10;
            let y1 = i32::from(y_row[x + 1]) << 10;
            let dst = p * 6;
            dst_row[dst] = ((y0 + r_off) >> 10).clamp(0, 255) as u8;
            dst_row[dst + 1] = ((y0 + g_off) >> 10).clamp(0, 255) as u8;
            dst_row[dst + 2] = ((y0 + b_off) >> 10).clamp(0, 255) as u8;
            dst_row[dst + 3] = ((y1 + r_off) >> 10).clamp(0, 255) as u8;
            dst_row[dst + 4] = ((y1 + g_off) >> 10).clamp(0, 255) as u8;
            dst_row[dst + 5] = ((y1 + b_off) >> 10).clamp(0, 255) as u8;
        }
        if has_odd {
            let x = pairs * 2;
            let u = i32::from(uv_row[x]) - 128;
            let v = i32::from(uv_row[x + 1]) - 128;
            let y0 = i32::from(y_row[x]) << 10;
            let dst = pairs * 6;
            dst_row[dst] = ((y0 + 1613 * v + 512) >> 10).clamp(0, 255) as u8;
            dst_row[dst + 1] = ((y0 - 192 * u - 479 * v + 512) >> 10).clamp(0, 255) as u8;
            dst_row[dst + 2] = ((y0 + 1900 * u + 512) >> 10).clamp(0, 255) as u8;
        }
    }
    Some(())
}

/// Converts a strided NV12 frame to packed RGB8. Odd dimensions are allowed: the last
/// odd row/column reuses the chroma sample of its pair. Returns `None` when a plane is
/// shorter than its declared stride and dimensions require.
pub fn nv12_frame_to_rgb(frame: &Nv12Frame) -> Option<Vec<u8>> {
    let mut rgb = Vec::new();
    nv12_frame_to_rgb_into(frame, &mut rgb)?;
    Some(rgb)
}

/// Encodes a decoded NV12 frame as a baseline JPEG with `quality` (1..=100),
/// reusing `rgb_scratch` and `output` across calls.
pub fn nv12_frame_to_jpeg_into(
    frame: &Nv12Frame,
    quality: u8,
    rgb_scratch: &mut Vec<u8>,
    output: &mut Vec<u8>,
) -> Result<(), String> {
    nv12_frame_to_rgb_into(frame, rgb_scratch).ok_or_else(|| "invalid nv12 frame".to_string())?;
    output.clear();
    JpegEncoder::new_with_quality(Cursor::new(output), quality.clamp(1, 100))
        .encode(
            rgb_scratch,
            frame.width,
            frame.height,
            ColorType::Rgb8.into(),
        )
        .map_err(|error| format!("failed to encode jpeg: {error}"))
}

/// Encodes a decoded NV12 frame as a baseline JPEG with `quality` (1..=100).
pub fn nv12_frame_to_jpeg(frame: &Nv12Frame, quality: u8) -> Result<Vec<u8>, String> {
    let mut rgb = Vec::new();
    let mut output = Vec::new();
    nv12_frame_to_jpeg_into(frame, quality, &mut rgb, &mut output)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, y_stride: usize, uv_stride: usize, luma: u8) -> Nv12Frame {
        let chroma_h = (height as usize).div_ceil(2);
        Nv12Frame {
            width,
            height,
            y_stride,
            uv_stride,
            y_plane: vec![luma; y_stride * height as usize],
            uv_plane: vec![128; uv_stride * chroma_h],
            timestamp_ms: 0,
        }
    }

    #[test]
    fn neutral_chroma_yields_gray_and_honours_stride() {
        let rgb = nv12_frame_to_rgb(&frame(3, 3, 8, 8, 100)).unwrap();
        assert_eq!(rgb.len(), 3 * 3 * 3);
        assert!(rgb.iter().all(|value| *value == 100));
    }

    #[test]
    fn short_planes_are_rejected() {
        let mut bad = frame(4, 4, 4, 4, 0);
        bad.uv_plane.truncate(3);
        assert!(nv12_frame_to_rgb(&bad).is_none());
        assert!(nv12_frame_to_rgb(&frame(4, 4, 2, 4, 0)).is_none());
    }

    #[test]
    fn jpeg_output_has_soi_and_eoi_markers() {
        let jpeg = nv12_frame_to_jpeg(&frame(16, 16, 16, 16, 60), 70).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
    }

    #[test]
    fn pooled_encoder_reuses_rgb_buffer_across_frames_and_resizes() {
        let mut encoder = Nv12JpegEncoder::default();
        let f1 = frame(64, 48, 80, 80, 90);
        let j1 = encoder.encode(&f1, 80).unwrap().to_vec();
        let cap_after_first = encoder.rgb_capacity();
        assert!(cap_after_first >= 64 * 48 * 3);

        // Second frame at same dimensions must not reallocate RGB scratch.
        let f2 = frame(64, 48, 80, 80, 140);
        let j2 = encoder.encode(&f2, 80).unwrap().to_vec();
        assert_eq!(encoder.rgb_capacity(), cap_after_first);
        assert_ne!(j1, j2);
        assert_eq!(&j2[..2], &[0xFF, 0xD8]);
        assert_eq!(&j2[j2.len() - 2..], &[0xFF, 0xD9]);

        // Odd smaller frame reuses existing capacity without shrinking/panicking.
        let odd = frame(17, 15, 32, 32, 110);
        let j_odd = encoder.encode(&odd, 75).unwrap();
        assert_eq!(&j_odd[..2], &[0xFF, 0xD8]);
        assert_eq!(encoder.rgb_capacity(), cap_after_first);

        // Invalid frame returns Err without poisoning subsequent encodes.
        let invalid = frame(0, 16, 16, 16, 0);
        assert!(encoder.encode(&invalid, 80).is_err());
        assert!(encoder.encode(&f1, 80).is_ok());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_frame_jpeg_4k_rgb_reuse() {
        use std::hint::black_box;
        use std::time::Instant;

        let f = frame(3840, 2160, 3840, 3840, 120);
        let mut rgb = Vec::new();
        // Warm up allocation once so steady-state measures zero-alloc reuse.
        nv12_frame_to_rgb_into(&f, &mut rgb).unwrap();
        let cap = rgb.capacity();

        let iters = 20u32;
        let t0 = Instant::now();
        for _ in 0..iters {
            nv12_frame_to_rgb_into(black_box(&f), &mut rgb).unwrap();
            black_box(&rgb);
        }
        assert_eq!(rgb.capacity(), cap);
        let reuse_ms = t0.elapsed().as_secs_f64() * 1e3 / f64::from(iters);
        println!("10WH_BENCH frame_jpeg_4k_nv12_to_rgb_reuse_ms={reuse_ms:.3} cap_bytes={cap}");
    }
}
