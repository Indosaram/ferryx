//! Converts decoded NV12 frames into JPEG images for presenters that cannot show NV12.

use std::io::Cursor;

use ferryx_rd_decode::Nv12Frame;
use image::{codecs::jpeg::JpegEncoder, ColorType};

/// Converts strided NV12 planes to packed RGB8 inside `out`, reusing its allocation.
/// Uses 2x2 chroma-hoisted Q14 fixed-point BT.709 arithmetic (`max_diff <= 1` LSB vs `f32`).
/// Odd dimensions are allowed: the last odd row/column reuses the chroma sample of its pair.
/// Returns `None` when a plane is shorter than its declared stride and dimensions require.
pub fn nv12_planes_to_rgb_into(
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    y_plane: &[u8],
    uv_plane: &[u8],
    out: &mut Vec<u8>,
) -> Option<()> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let chroma_w = w.div_ceil(2) * 2;
    let chroma_h = h.div_ceil(2);
    if y_stride < w
        || uv_stride < chroma_w
        || y_plane.len() < y_stride.checked_mul(h - 1)?.checked_add(w)?
        || uv_plane.len() < uv_stride.checked_mul(chroma_h - 1)?.checked_add(chroma_w)?
    {
        return None;
    }
    let rgb_len = w.checked_mul(h)?.checked_mul(3)?;
    out.clear();
    out.resize(rgb_len, 0);

    let row_bytes = w * 3;
    let pair_w = w / 2;
    let mut y = 0usize;
    while y + 1 < h {
        let y_row0 = &y_plane[y * y_stride..y * y_stride + w];
        let y_row1 = &y_plane[(y + 1) * y_stride..(y + 1) * y_stride + w];
        let uv_row = &uv_plane[(y / 2) * uv_stride..(y / 2) * uv_stride + chroma_w];
        let (dst0, rest) = out[y * row_bytes..(y + 2) * row_bytes].split_at_mut(row_bytes);
        let dst1 = &mut rest[..row_bytes];

        for cx in 0..pair_w {
            let u = i32::from(uv_row[cx * 2]) - 128;
            let v = i32::from(uv_row[cx * 2 + 1]) - 128;
            let r_off = 25802 * v + 8192;
            let g_off = -3069 * u - 7669 * v + 8192;
            let b_off = 30402 * u + 8192;

            let px = cx * 2;
            let di = px * 3;

            let y00 = i32::from(y_row0[px]) << 14;
            dst0[di] = ((y00 + r_off) >> 14).clamp(0, 255) as u8;
            dst0[di + 1] = ((y00 + g_off) >> 14).clamp(0, 255) as u8;
            dst0[di + 2] = ((y00 + b_off) >> 14).clamp(0, 255) as u8;

            let y01 = i32::from(y_row0[px + 1]) << 14;
            dst0[di + 3] = ((y01 + r_off) >> 14).clamp(0, 255) as u8;
            dst0[di + 4] = ((y01 + g_off) >> 14).clamp(0, 255) as u8;
            dst0[di + 5] = ((y01 + b_off) >> 14).clamp(0, 255) as u8;

            let y10 = i32::from(y_row1[px]) << 14;
            dst1[di] = ((y10 + r_off) >> 14).clamp(0, 255) as u8;
            dst1[di + 1] = ((y10 + g_off) >> 14).clamp(0, 255) as u8;
            dst1[di + 2] = ((y10 + b_off) >> 14).clamp(0, 255) as u8;

            let y11 = i32::from(y_row1[px + 1]) << 14;
            dst1[di + 3] = ((y11 + r_off) >> 14).clamp(0, 255) as u8;
            dst1[di + 4] = ((y11 + g_off) >> 14).clamp(0, 255) as u8;
            dst1[di + 5] = ((y11 + b_off) >> 14).clamp(0, 255) as u8;
        }
        if w & 1 != 0 {
            let px = w - 1;
            let cx = pair_w;
            let u = i32::from(uv_row[cx * 2]) - 128;
            let v = i32::from(uv_row[cx * 2 + 1]) - 128;
            let r_off = 25802 * v + 8192;
            let g_off = -3069 * u - 7669 * v + 8192;
            let b_off = 30402 * u + 8192;
            let di = px * 3;

            let y0 = i32::from(y_row0[px]) << 14;
            dst0[di] = ((y0 + r_off) >> 14).clamp(0, 255) as u8;
            dst0[di + 1] = ((y0 + g_off) >> 14).clamp(0, 255) as u8;
            dst0[di + 2] = ((y0 + b_off) >> 14).clamp(0, 255) as u8;

            let y1 = i32::from(y_row1[px]) << 14;
            dst1[di] = ((y1 + r_off) >> 14).clamp(0, 255) as u8;
            dst1[di + 1] = ((y1 + g_off) >> 14).clamp(0, 255) as u8;
            dst1[di + 2] = ((y1 + b_off) >> 14).clamp(0, 255) as u8;
        }
        y += 2;
    }
    if y < h {
        let y_row = &y_plane[y * y_stride..y * y_stride + w];
        let uv_row = &uv_plane[(y / 2) * uv_stride..(y / 2) * uv_stride + chroma_w];
        let dst = &mut out[y * row_bytes..(y + 1) * row_bytes];
        for cx in 0..pair_w {
            let u = i32::from(uv_row[cx * 2]) - 128;
            let v = i32::from(uv_row[cx * 2 + 1]) - 128;
            let r_off = 25802 * v + 8192;
            let g_off = -3069 * u - 7669 * v + 8192;
            let b_off = 30402 * u + 8192;

            let px = cx * 2;
            let di = px * 3;
            let y0 = i32::from(y_row[px]) << 14;
            dst[di] = ((y0 + r_off) >> 14).clamp(0, 255) as u8;
            dst[di + 1] = ((y0 + g_off) >> 14).clamp(0, 255) as u8;
            dst[di + 2] = ((y0 + b_off) >> 14).clamp(0, 255) as u8;

            let y1 = i32::from(y_row[px + 1]) << 14;
            dst[di + 3] = ((y1 + r_off) >> 14).clamp(0, 255) as u8;
            dst[di + 4] = ((y1 + g_off) >> 14).clamp(0, 255) as u8;
            dst[di + 5] = ((y1 + b_off) >> 14).clamp(0, 255) as u8;
        }
        if w & 1 != 0 {
            let px = w - 1;
            let cx = pair_w;
            let u = i32::from(uv_row[cx * 2]) - 128;
            let v = i32::from(uv_row[cx * 2 + 1]) - 128;
            let r_off = 25802 * v + 8192;
            let g_off = -3069 * u - 7669 * v + 8192;
            let b_off = 30402 * u + 8192;
            let di = px * 3;
            let y0 = i32::from(y_row[px]) << 14;
            dst[di] = ((y0 + r_off) >> 14).clamp(0, 255) as u8;
            dst[di + 1] = ((y0 + g_off) >> 14).clamp(0, 255) as u8;
            dst[di + 2] = ((y0 + b_off) >> 14).clamp(0, 255) as u8;
        }
    }
    Some(())
}

/// Converts a strided NV12 frame to packed RGB8. Odd dimensions are allowed: the last
/// odd row/column reuses the chroma sample of its pair. Returns `None` when a plane is
/// shorter than its declared stride and dimensions require.
pub fn nv12_frame_to_rgb(frame: &Nv12Frame) -> Option<Vec<u8>> {
    let mut rgb = Vec::new();
    nv12_planes_to_rgb_into(
        frame.width,
        frame.height,
        frame.y_stride,
        frame.uv_stride,
        &frame.y_plane,
        &frame.uv_plane,
        &mut rgb,
    )?;
    Some(rgb)
}

/// Encodes strided NV12 planes as a baseline JPEG with `quality` (1..=100),
/// reusing `rgb_scratch` and `output` across frames to avoid steady-state allocations.
#[allow(clippy::too_many_arguments)]
pub fn nv12_planes_to_jpeg_into(
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    y_plane: &[u8],
    uv_plane: &[u8],
    quality: u8,
    rgb_scratch: &mut Vec<u8>,
    output: &mut Vec<u8>,
) -> Result<(), String> {
    nv12_planes_to_rgb_into(
        width,
        height,
        y_stride,
        uv_stride,
        y_plane,
        uv_plane,
        rgb_scratch,
    )
    .ok_or_else(|| "invalid nv12 frame".to_string())?;
    output.clear();
    JpegEncoder::new_with_quality(Cursor::new(&mut *output), quality.clamp(1, 100))
        .encode(rgb_scratch, width, height, ColorType::Rgb8.into())
        .map_err(|error| format!("failed to encode jpeg: {error}"))
}

/// Encodes a decoded NV12 frame as a baseline JPEG with `quality` (1..=100),
/// reusing caller-owned `rgb_scratch` and `output` buffers.
pub fn nv12_frame_to_jpeg_into(
    frame: &Nv12Frame,
    quality: u8,
    rgb_scratch: &mut Vec<u8>,
    output: &mut Vec<u8>,
) -> Result<(), String> {
    nv12_planes_to_jpeg_into(
        frame.width,
        frame.height,
        frame.y_stride,
        frame.uv_stride,
        &frame.y_plane,
        &frame.uv_plane,
        quality,
        rgb_scratch,
        output,
    )
}

/// Encodes a decoded NV12 frame as a baseline JPEG with `quality` (1..=100).
pub fn nv12_frame_to_jpeg(frame: &Nv12Frame, quality: u8) -> Result<Vec<u8>, String> {
    let mut rgb_scratch = Vec::new();
    let mut output = Vec::new();
    nv12_frame_to_jpeg_into(frame, quality, &mut rgb_scratch, &mut output)?;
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
    fn fixed_point_bt709_matches_float_within_one_lsb() {
        let (w, h) = (32u32, 16u32);
        let mut y_plane = Vec::with_capacity((w * h) as usize);
        let mut uv_plane = Vec::with_capacity((w * (h / 2)) as usize);
        for y in 0..h {
            for x in 0..w {
                y_plane.push(((y * 16 + x * 8) & 0xFF) as u8);
            }
        }
        for y in 0..(h / 2) {
            for x in 0..(w / 2) {
                uv_plane.push(((x * 16) & 0xFF) as u8);
                uv_plane.push(((y * 32 + 16) & 0xFF) as u8);
            }
        }
        let f = Nv12Frame {
            width: w,
            height: h,
            y_stride: w as usize,
            uv_stride: w as usize,
            y_plane,
            uv_plane,
            timestamp_ms: 0,
        };
        let actual = nv12_frame_to_rgb(&f).unwrap();
        let mut max_diff = 0u8;
        for y in 0..h as usize {
            for x in 0..w as usize {
                let y_val = f32::from(f.y_plane[y * w as usize + x]);
                let uv_idx = (y / 2) * w as usize + (x / 2) * 2;
                let u_val = f32::from(f.uv_plane[uv_idx]) - 128.0;
                let v_val = f32::from(f.uv_plane[uv_idx + 1]) - 128.0;
                let ref_r = (y_val + 1.5748 * v_val).clamp(0.0, 255.0) as u8;
                let ref_g = (y_val - 0.1873 * u_val - 0.4681 * v_val).clamp(0.0, 255.0) as u8;
                let ref_b = (y_val + 1.8556 * u_val).clamp(0.0, 255.0) as u8;
                let di = (y * w as usize + x) * 3;
                max_diff = max_diff.max(actual[di].abs_diff(ref_r));
                max_diff = max_diff.max(actual[di + 1].abs_diff(ref_g));
                max_diff = max_diff.max(actual[di + 2].abs_diff(ref_b));
            }
        }
        assert!(max_diff <= 1, "expected max_diff <= 1, got {max_diff}");
    }

    #[test]
    fn odd_dimensions_and_padded_stride_round_trip_jpeg() {
        let f = frame(17, 13, 32, 32, 120);
        let jpeg = nv12_frame_to_jpeg(&f, 75).unwrap();
        let decoded = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
            .expect("valid JPEG output");
        assert_eq!((decoded.width(), decoded.height()), (17, 13));
    }

    #[test]
    fn nv12_planes_to_jpeg_into_reuses_scratch_and_output_buffers() {
        let f = frame(32, 32, 48, 48, 90);
        let mut scratch = Vec::new();
        let mut output = Vec::new();
        nv12_frame_to_jpeg_into(&f, 70, &mut scratch, &mut output).unwrap();
        let scratch_ptr = scratch.as_ptr();
        let out_ptr = output.as_ptr();
        assert!(!output.is_empty());
        nv12_frame_to_jpeg_into(&f, 70, &mut scratch, &mut output).unwrap();
        assert_eq!(scratch.as_ptr(), scratch_ptr);
        assert_eq!(output.as_ptr(), out_ptr);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_nv12_frame_to_rgb_and_jpeg() {
        let f = frame(1920, 1080, 1920, 1920, 128);
        let iters = 10u32;
        let t0 = std::time::Instant::now();
        let mut bytes = 0usize;
        for _ in 0..iters {
            let rgb = nv12_frame_to_rgb(&f).unwrap();
            bytes = bytes.wrapping_add(rgb.len());
        }
        let rgb_ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        nv12_frame_to_jpeg_into(&f, 70, &mut scratch, &mut out).unwrap();
        let t1 = std::time::Instant::now();
        for _ in 0..iters {
            nv12_frame_to_jpeg_into(&f, 70, &mut scratch, &mut out).unwrap();
            bytes = bytes.wrapping_add(out.len());
        }
        let jpeg_ms = t1.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);
        println!(
            "10WH_BENCH frame_jpeg_1080p rgb_2x2_ms={rgb_ms:.2} jpeg_reuse_ms={jpeg_ms:.2} bytes={bytes}"
        );
    }
}
