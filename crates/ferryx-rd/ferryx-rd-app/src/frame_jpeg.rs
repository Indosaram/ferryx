//! Converts decoded NV12 frames into JPEG images for presenters that cannot show NV12.

use std::io::Cursor;

use ferryx_rd_decode::Nv12Frame;
use image::{codecs::jpeg::JpegEncoder, ColorType};

#[inline(always)]
fn clamp_u8(val: i32) -> u8 {
    val.clamp(0, 255) as u8
}

#[inline(always)]
fn write_pixel(dst: &mut [u8], luma: u8, dr: i32, dg: i32, db: i32) {
    let y = (i32::from(luma) << 14) + 8_192;
    dst[0] = clamp_u8((y + dr) >> 14);
    dst[1] = clamp_u8((y + dg) >> 14);
    dst[2] = clamp_u8((y + db) >> 14);
}

#[inline(always)]
fn chroma_deltas(u_byte: u8, v_byte: u8) -> (i32, i32, i32) {
    // BT.709 full-range 14-bit fixed-point coefficients (scale = 16384):
    // 1.5748 * 16384 = 25802, 0.1873 * 16384 = 3069,
    // 0.4681 * 16384 = 7669,  1.8556 * 16384 = 30402.
    let u = i32::from(u_byte) - 128;
    let v = i32::from(v_byte) - 128;
    let dr = 25_802 * v;
    let dg = -3_069 * u - 7_669 * v;
    let db = 30_402 * u;
    (dr, dg, db)
}

/// Converts strided NV12 planes to packed RGB8 using fixed-point BT.709 integer math,
/// processing 2×2 pixel blocks per chroma sample directly into a pre-sized buffer.
pub(crate) fn nv12_planes_to_rgb(
    width: u32,
    height: u32,
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
) -> Option<Vec<u8>> {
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
    let row_bytes = w * 3;
    let mut rgb = vec![0_u8; rgb_len];
    let pair_cols = w / 2;
    let has_odd_col = w % 2 != 0;

    for y_pair in 0..(h / 2) {
        let y0 = y_pair * 2;
        let y_row0 = &y_plane[y0 * y_stride..y0 * y_stride + w];
        let y_row1 = &y_plane[(y0 + 1) * y_stride..(y0 + 1) * y_stride + w];
        let uv_row = &uv_plane[y_pair * uv_stride..y_pair * uv_stride + chroma_w];
        let (rgb_row0, rgb_row1) =
            rgb[y0 * row_bytes..(y0 + 2) * row_bytes].split_at_mut(row_bytes);

        let y0_pairs = y_row0.chunks_exact(2);
        let y1_pairs = y_row1.chunks_exact(2);
        let uv_pairs = uv_row.chunks_exact(2);
        let rgb0_pairs = rgb_row0.chunks_exact_mut(6);
        let rgb1_pairs = rgb_row1.chunks_exact_mut(6);

        for ((((yp0, yp1), uvp), out0), out1) in y0_pairs
            .zip(y1_pairs)
            .zip(uv_pairs)
            .zip(rgb0_pairs)
            .zip(rgb1_pairs)
        {
            let (dr, dg, db) = chroma_deltas(uvp[0], uvp[1]);
            write_pixel(&mut out0[0..3], yp0[0], dr, dg, db);
            write_pixel(&mut out0[3..6], yp0[1], dr, dg, db);
            write_pixel(&mut out1[0..3], yp1[0], dr, dg, db);
            write_pixel(&mut out1[3..6], yp1[1], dr, dg, db);
        }

        if has_odd_col {
            let x = pair_cols * 2;
            let (dr, dg, db) = chroma_deltas(uv_row[x], uv_row[x + 1]);
            let dst = x * 3;
            write_pixel(&mut rgb_row0[dst..dst + 3], y_row0[x], dr, dg, db);
            write_pixel(&mut rgb_row1[dst..dst + 3], y_row1[x], dr, dg, db);
        }
    }

    if h % 2 != 0 {
        let y = h - 1;
        let y_row = &y_plane[y * y_stride..y * y_stride + w];
        let uv_row = &uv_plane[(y / 2) * uv_stride..(y / 2) * uv_stride + chroma_w];
        let rgb_row = &mut rgb[y * row_bytes..(y + 1) * row_bytes];

        for ((yp, uvp), out) in y_row
            .chunks_exact(2)
            .zip(uv_row.chunks_exact(2))
            .zip(rgb_row.chunks_exact_mut(6))
        {
            let (dr, dg, db) = chroma_deltas(uvp[0], uvp[1]);
            write_pixel(&mut out[0..3], yp[0], dr, dg, db);
            write_pixel(&mut out[3..6], yp[1], dr, dg, db);
        }

        if has_odd_col {
            let x = pair_cols * 2;
            let (dr, dg, db) = chroma_deltas(uv_row[x], uv_row[x + 1]);
            let dst = x * 3;
            write_pixel(&mut rgb_row[dst..dst + 3], y_row[x], dr, dg, db);
        }
    }

    Some(rgb)
}

/// Converts a strided NV12 frame to packed RGB8. Odd dimensions are allowed: the last
/// odd row/column reuses the chroma sample of its pair. Returns `None` when a plane is
/// shorter than its declared stride and dimensions require.
pub fn nv12_frame_to_rgb(frame: &Nv12Frame) -> Option<Vec<u8>> {
    nv12_planes_to_rgb(
        frame.width,
        frame.height,
        &frame.y_plane,
        frame.y_stride,
        &frame.uv_plane,
        frame.uv_stride,
    )
}

/// Encodes a decoded NV12 frame as a baseline JPEG with `quality` (1..=100).
pub fn nv12_frame_to_jpeg(frame: &Nv12Frame, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = nv12_frame_to_rgb(frame).ok_or_else(|| "invalid nv12 frame".to_string())?;
    let mut output = Vec::new();
    JpegEncoder::new_with_quality(Cursor::new(&mut output), quality.clamp(1, 100))
        .encode(&rgb, frame.width, frame.height, ColorType::Rgb8.into())
        .map_err(|error| format!("failed to encode jpeg: {error}"))?;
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
    fn fixed_point_matches_bt709_f32_reference_within_one_lsb() {
        fn ref_bt709(frame: &Nv12Frame) -> Vec<u8> {
            let w = frame.width as usize;
            let h = frame.height as usize;
            let mut out = Vec::with_capacity(w * h * 3);
            for y in 0..h {
                let y_row = &frame.y_plane[y * frame.y_stride..y * frame.y_stride + w];
                let uv_row = &frame.uv_plane[(y / 2) * frame.uv_stride..];
                for (x, luma) in y_row.iter().enumerate() {
                    let uv = (x / 2) * 2;
                    let y_val = f32::from(*luma);
                    let u_val = f32::from(uv_row[uv]) - 128.0;
                    let v_val = f32::from(uv_row[uv + 1]) - 128.0;
                    out.push((y_val + 1.5748 * v_val).clamp(0.0, 255.0) as u8);
                    out.push((y_val - 0.1873 * u_val - 0.4681 * v_val).clamp(0.0, 255.0) as u8);
                    out.push((y_val + 1.8556 * u_val).clamp(0.0, 255.0) as u8);
                }
            }
            out
        }

        for (w, h, y_stride, uv_stride) in [
            (2u32, 2u32, 2usize, 2usize),
            (3, 3, 8, 8),
            (5, 4, 12, 12),
            (4, 5, 10, 10),
            (17, 13, 32, 32),
            (64, 48, 80, 80),
        ] {
            let chroma_h = (h as usize).div_ceil(2);
            let mut y_plane = vec![0xEE; y_stride * h as usize];
            let mut uv_plane = vec![0xEE; uv_stride * chroma_h];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    y_plane[y * y_stride + x] = ((x * 37 + y * 53) & 0xFF) as u8;
                }
            }
            for cy in 0..chroma_h {
                for cx in 0..(w as usize).div_ceil(2) {
                    uv_plane[cy * uv_stride + cx * 2] = ((cx * 71 + cy * 29) & 0xFF) as u8;
                    uv_plane[cy * uv_stride + cx * 2 + 1] = ((cx * 43 + cy * 97) & 0xFF) as u8;
                }
            }
            let f = Nv12Frame {
                width: w,
                height: h,
                y_stride,
                uv_stride,
                y_plane,
                uv_plane,
                timestamp_ms: 0,
            };
            let fast = nv12_frame_to_rgb(&f).expect("fast rgb");
            let reference = ref_bt709(&f);
            assert_eq!(fast.len(), reference.len());
            let max_diff = fast
                .iter()
                .zip(reference.iter())
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(0);
            assert!(
                max_diff <= 1,
                "{w}x{h} (strides {y_stride}/{uv_stride}) max_diff={max_diff} > 1 LSB"
            );
        }
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_nv12_rgb_and_jpeg_1080p_and_4k() {
        use std::time::Instant;
        for (label, w, h, rgb_iters, jpeg_iters) in [
            ("1080p", 1920u32, 1080u32, 30, 10),
            ("4K", 3840u32, 2160u32, 10, 4),
        ] {
            let f = frame(w, h, w as usize, w as usize, 128);
            let t_rgb = Instant::now();
            let mut rgb_bytes = 0usize;
            for _ in 0..rgb_iters {
                let rgb = nv12_frame_to_rgb(&f).expect("rgb");
                rgb_bytes += rgb.len();
            }
            let rgb_ms = t_rgb.elapsed().as_secs_f64() * 1000.0 / rgb_iters as f64;

            let t_jpg = Instant::now();
            let mut jpg_bytes = 0usize;
            for _ in 0..jpeg_iters {
                let jpg = nv12_frame_to_jpeg(&f, 72).expect("jpeg");
                jpg_bytes += jpg.len();
            }
            let jpg_ms = t_jpg.elapsed().as_secs_f64() * 1000.0 / jpeg_iters as f64;
            eprintln!(
                "10WH_BENCH nv12_{label} rgb_avg_ms={rgb_ms:.2} jpeg_avg_ms={jpg_ms:.2} rgb_kb={:.1} jpg_kb={:.1}",
                rgb_bytes as f64 / rgb_iters as f64 / 1024.0,
                jpg_bytes as f64 / jpeg_iters as f64 / 1024.0
            );
        }
    }
}
