use ferryx_rd_proto::ClipboardImageChunk;
use std::{
    collections::HashSet,
    io,
    time::{Duration, Instant},
};

pub(crate) const LIMIT: usize = 8 * 1024 * 1024;
const MAX_DECODED_BYTES: u64 = 64 * 1024 * 1024;
const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc as u8) ^ byte) as usize];
    }
    !crc
}

#[derive(Default)]
pub(crate) struct Assembly {
    active: Option<(u32, usize, Instant, Vec<u8>)>,
    used: HashSet<u32>,
}

impl Assembly {
    pub(crate) fn cancel(&mut self) {
        self.active = None;
    }

    pub(crate) fn expire(&mut self, now: Instant) {
        if self.active.as_ref().is_some_and(|(_, _, started, _)| {
            now.saturating_duration_since(*started) >= Duration::from_secs(5)
        }) {
            self.cancel();
        }
    }

    pub(crate) fn push(
        &mut self,
        chunk: ClipboardImageChunk,
        now: Instant,
    ) -> io::Result<Option<Vec<u8>>> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid clipboard image transfer",
            )
        };
        self.expire(now);
        let total = chunk.total_bytes as usize;
        if !(8..=LIMIT).contains(&total)
            || chunk.png_bytes.is_empty()
            || chunk.png_bytes.len() > 65536
        {
            self.cancel();
            return Err(invalid());
        }
        if chunk.offset == 0 {
            if self.used.len() >= 65536
                || !self.used.insert(chunk.transfer_id)
                || !chunk.png_bytes.starts_with(SIGNATURE)
            {
                self.cancel();
                return Err(invalid());
            }
            self.active = Some((chunk.transfer_id, total, now, Vec::with_capacity(total)));
        }
        let Some((id, expected, _, bytes)) = self.active.as_mut() else {
            return Err(invalid());
        };
        if *id != chunk.transfer_id
            || *expected != total
            || bytes.len() != chunk.offset as usize
            || bytes.len() + chunk.png_bytes.len() > total
        {
            self.cancel();
            return Err(invalid());
        }
        bytes.extend_from_slice(&chunk.png_bytes);
        if bytes.len() != total {
            return Ok(None);
        }
        let (_, _, _, bytes) = self.active.take().ok_or_else(invalid)?;
        validate_png(&bytes)?;
        Ok(Some(bytes))
    }
}

/// Validates PNG signature, `IHDR` geometry/color/bit-depth/decoded-size bounds
/// (<= 64 MiB), chunk framing, ordering (`IHDR`, `PLTE` if indexed, contiguous
/// `IDAT`, terminating `IEND`), and per-chunk IEEE CRC32 without allocating or
/// inflating the 33–64 MiB uncompressed pixel buffer on the session thread.
pub(crate) fn validate_png(bytes: &[u8]) -> io::Result<()> {
    let invalid = |msg: &'static str| io::Error::new(io::ErrorKind::InvalidData, msg);
    if bytes.len() > LIMIT || bytes.len() < SIGNATURE.len() + 12 || !bytes.starts_with(SIGNATURE) {
        return Err(invalid("invalid PNG"));
    }

    let mut offset = SIGNATURE.len();
    let mut needs_plte = false;
    let mut seen_plte = false;
    let mut seen_idat = false;
    let mut idat_ended = false;

    while offset < bytes.len() {
        let header_end = offset
            .checked_add(8)
            .ok_or_else(|| invalid("PNG chunk offset overflow"))?;
        if header_end > bytes.len() {
            return Err(invalid("truncated PNG chunk header"));
        }
        let chunk_len = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]);
        if chunk_len > 0x7fff_ffff {
            return Err(invalid("PNG chunk length exceeds specification limit"));
        }
        let data_start = header_end;
        let data_end = data_start
            .checked_add(chunk_len as usize)
            .ok_or_else(|| invalid("PNG chunk length overflow"))?;
        let crc_end = data_end
            .checked_add(4)
            .ok_or_else(|| invalid("PNG chunk CRC overflow"))?;
        if crc_end > bytes.len() {
            return Err(invalid("truncated PNG chunk"));
        }

        let chunk_type = &bytes[offset + 4..offset + 8];
        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        if crc32(&bytes[offset + 4..data_end]) != expected_crc {
            return Err(invalid("PNG chunk CRC mismatch"));
        }

        let data = &bytes[data_start..data_end];
        if offset == SIGNATURE.len() {
            if chunk_type != b"IHDR" || data.len() != 13 {
                return Err(invalid("PNG must begin with 13-byte IHDR"));
            }
            let width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            let height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
            let bit_depth = data[8];
            let color_type = data[9];
            let compression = data[10];
            let filter = data[11];
            let interlace = data[12];
            if width == 0
                || height == 0
                || width > 0x7fff_ffff
                || height > 0x7fff_ffff
                || compression != 0
                || filter != 0
                || interlace > 1
            {
                return Err(invalid("invalid PNG IHDR parameters"));
            }
            let channels: u64 = match (color_type, bit_depth) {
                (0, 1 | 2 | 4 | 8 | 16) => 1,
                (2, 8 | 16) => 3,
                (3, 1 | 2 | 4 | 8) => 1,
                (4, 8 | 16) => 2,
                (6, 8 | 16) => 4,
                _ => return Err(invalid("invalid PNG color type or bit depth")),
            };
            let bits_per_pixel = channels * u64::from(bit_depth);
            let row_bits = u64::from(width)
                .checked_mul(bits_per_pixel)
                .ok_or_else(|| invalid("PNG row size overflow"))?;
            let row_bytes = row_bits
                .checked_add(7)
                .ok_or_else(|| invalid("PNG row size overflow"))?
                / 8;
            let decoded_bytes = row_bytes
                .checked_mul(u64::from(height))
                .ok_or_else(|| invalid("PNG decoded size overflow"))?;
            if decoded_bytes > MAX_DECODED_BYTES {
                return Err(invalid("PNG decoded size exceeds limit"));
            }
            needs_plte = color_type == 3;
        } else {
            match chunk_type {
                b"IHDR" => return Err(invalid("duplicate PNG IHDR chunk")),
                b"PLTE" => {
                    if seen_plte
                        || seen_idat
                        || data.is_empty()
                        || data.len() > 768
                        || data.len() % 3 != 0
                    {
                        return Err(invalid("invalid PNG PLTE chunk"));
                    }
                    seen_plte = true;
                }
                b"IDAT" => {
                    if idat_ended || (needs_plte && !seen_plte) {
                        return Err(invalid("misplaced PNG IDAT chunk"));
                    }
                    seen_idat = true;
                }
                b"IEND" => {
                    if !data.is_empty() || !seen_idat || crc_end != bytes.len() {
                        return Err(invalid("invalid PNG IEND chunk"));
                    }
                    return Ok(());
                }
                _ => {
                    if seen_idat {
                        idat_ended = true;
                    }
                }
            }
        }

        offset = crc_end;
    }

    Err(invalid("PNG missing IEND chunk"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgb);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[1, 1, 1]).unwrap();
        }
        bytes
    }

    fn append_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    #[test]
    fn ordered_chunks_apply_only_on_completion() {
        let bytes = png();
        let mut assembly = Assembly::default();
        let now = Instant::now();
        assert!(assembly
            .push(
                ClipboardImageChunk {
                    transfer_id: 1,
                    total_bytes: bytes.len() as u32,
                    offset: 0,
                    png_bytes: bytes[..8].to_vec(),
                },
                now,
            )
            .unwrap()
            .is_none());
        assert_eq!(
            assembly
                .push(
                    ClipboardImageChunk {
                        transfer_id: 1,
                        total_bytes: bytes.len() as u32,
                        offset: 8,
                        png_bytes: bytes[8..].to_vec(),
                    },
                    now,
                )
                .unwrap(),
            Some(bytes)
        );
    }

    #[test]
    fn gaps_and_reused_ids_are_rejected() {
        let mut assembly = Assembly::default();
        let now = Instant::now();
        let first = ClipboardImageChunk {
            transfer_id: 1,
            total_bytes: 20,
            offset: 0,
            png_bytes: SIGNATURE.to_vec(),
        };
        assembly.push(first.clone(), now).unwrap();
        assembly.cancel();
        assert!(assembly.push(first, now).is_err());
        assert!(assembly
            .push(
                ClipboardImageChunk {
                    transfer_id: 2,
                    total_bytes: 20,
                    offset: 8,
                    png_bytes: vec![0],
                },
                now,
            )
            .is_err());
    }

    #[test]
    fn expired_partial_transfer_is_rejected() {
        let mut assembly = Assembly::default();
        let now = Instant::now();
        assembly
            .push(
                ClipboardImageChunk {
                    transfer_id: 1,
                    total_bytes: 20,
                    offset: 0,
                    png_bytes: SIGNATURE.to_vec(),
                },
                now,
            )
            .unwrap();
        assert!(assembly
            .push(
                ClipboardImageChunk {
                    transfer_id: 1,
                    total_bytes: 20,
                    offset: 8,
                    png_bytes: vec![0],
                },
                now + Duration::from_secs(5),
            )
            .is_err());
    }

    #[test]
    fn validate_png_rejects_corrupt_truncated_and_decompression_bomb_headers() {
        let valid = png();
        assert!(validate_png(&valid).is_ok());

        // Bad signature
        let mut bad_sig = valid.clone();
        bad_sig[0] = 0;
        assert!(validate_png(&bad_sig).is_err());

        // Corrupt CRC in IHDR
        let mut bad_crc = valid.clone();
        bad_crc[29] ^= 0x01;
        assert!(validate_png(&bad_crc).is_err());

        // Truncated before IEND
        assert!(validate_png(&valid[..valid.len() - 4]).is_err());

        // Trailing garbage after IEND
        let mut trailing = valid.clone();
        trailing.push(0);
        assert!(validate_png(&trailing).is_err());

        // Decompression bomb: 16384x16384 RGBA = 1 GiB (> 64 MiB limit)
        let mut bomb = SIGNATURE.to_vec();
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&16384u32.to_be_bytes());
        ihdr[4..8].copy_from_slice(&16384u32.to_be_bytes());
        ihdr[8] = 8; // bit depth
        ihdr[9] = 6; // RGBA
        append_chunk(&mut bomb, b"IHDR", &ihdr);
        append_chunk(&mut bomb, b"IDAT", &[0x78, 0x01]);
        append_chunk(&mut bomb, b"IEND", &[]);
        assert!(validate_png(&bomb).is_err());

        // Missing IDAT
        let mut no_idat = SIGNATURE.to_vec();
        let mut ihdr_small = [0u8; 13];
        ihdr_small[0..4].copy_from_slice(&4u32.to_be_bytes());
        ihdr_small[4..8].copy_from_slice(&4u32.to_be_bytes());
        ihdr_small[8] = 8;
        ihdr_small[9] = 6;
        append_chunk(&mut no_idat, b"IHDR", &ihdr_small);
        append_chunk(&mut no_idat, b"IEND", &[]);
        assert!(validate_png(&no_idat).is_err());

        // Indexed PNG without PLTE
        let mut no_plte = SIGNATURE.to_vec();
        let mut ihdr_idx = ihdr_small;
        ihdr_idx[9] = 3; // Indexed
        append_chunk(&mut no_plte, b"IHDR", &ihdr_idx);
        append_chunk(&mut no_plte, b"IDAT", &[0]);
        append_chunk(&mut no_plte, b"IEND", &[]);
        assert!(validate_png(&no_plte).is_err());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_clipboard_validate_png_4k() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 3840, 2160);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header().unwrap();
            let pixels = vec![0x42u8; 3840 * 2160 * 4];
            writer.write_image_data(&pixels).unwrap();
        }
        let start = Instant::now();
        for _ in 0..100 {
            validate_png(&bytes).unwrap();
        }
        let elapsed_us = start.elapsed().as_micros();
        println!(
            "10WH_BENCH clipboard_validate_png_4k png_bytes={} total_100x_us={} per_call_us={}",
            bytes.len(),
            elapsed_us,
            elapsed_us / 100
        );
    }
}
