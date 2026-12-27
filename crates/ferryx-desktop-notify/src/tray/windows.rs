//! Windows tray: the attention label as the notification-area tooltip and a numeric overlay
//! badge drawn into the tray bitmap, so the count is readable without hovering.

#[cfg(target_os = "windows")]
use tauri::image::Image;
#[cfg(target_os = "windows")]
use tauri::tray::TrayIcon;
#[cfg(target_os = "windows")]
use tauri::Runtime;

#[cfg(target_os = "windows")]
pub(super) fn apply_count<R: Runtime>(
    tray: &TrayIcon<R>,
    base_icon: &Image<'static>,
    count: u32,
    label: &str,
) -> tauri::Result<()> {
    tray.set_tooltip(Some(label))?;
    let (width, height) = (base_icon.width(), base_icon.height());
    let rgba = compose_badge_icon(base_icon.rgba(), width, height, count);
    tray.set_icon(Some(Image::new_owned(rgba, width, height)))
}

const BADGE_RGBA: [u8; 4] = [0xD9, 0x2D, 0x20, 0xFF];
const GLYPH_RGBA: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];
const GLYPH_WIDTH: u32 = 3;
const GLYPH_HEIGHT: u32 = 5;

/// 3x5 bitmap glyphs; each row's low three bits are the pixels, most significant on the left.
fn glyph(ch: char) -> Option<[u8; 5]> {
    Some(match ch {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b010, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        '+' => [0b000, 0b010, 0b111, 0b010, 0b000],
        _ => return None,
    })
}

/// Text inside the badge: nothing at 0, the count up to 99, then `99+`.
pub(super) fn badge_text(count: u32) -> Option<String> {
    match count {
        0 => None,
        1..=99 => Some(count.to_string()),
        _ => Some("99+".to_string()),
    }
}

/// Returns `base` with a filled badge circle in the bottom-right corner and the count drawn
/// in it at an integer scale, so the digits stay pixel-crisp at any icon size. A buffer that
/// does not match `width * height * 4` is returned unchanged.
pub(super) fn compose_badge_icon(base: &[u8], width: u32, height: u32, count: u32) -> Vec<u8> {
    let mut out = base.to_vec();
    let Some(text) = badge_text(count) else {
        return out;
    };
    if width == 0 || height == 0 || base.len() != (width as usize) * (height as usize) * 4 {
        return out;
    }
    let diameter = (width.min(height) * 5 / 8)
        .max(GLYPH_HEIGHT + 2)
        .min(width.min(height));
    let left = width - diameter;
    let top = height - diameter;
    let radius = diameter as f32 / 2.0;
    let (center_x, center_y) = (left as f32 + radius, top as f32 + radius);
    for y in top..height {
        for x in left..width {
            let dx = x as f32 + 0.5 - center_x;
            let dy = y as f32 + 0.5 - center_y;
            if dx * dx + dy * dy <= radius * radius {
                put_pixel(&mut out, width, x, y, BADGE_RGBA);
            }
        }
    }

    let chars = text.chars().count() as u32;
    let text_units_wide = chars * (GLYPH_WIDTH + 1) - 1;
    let scale = (diameter * 4 / 5 / text_units_wide)
        .min(diameter * 3 / 5 / GLYPH_HEIGHT)
        .max(1);
    let text_width = text_units_wide * scale;
    let text_height = GLYPH_HEIGHT * scale;
    let origin_x = left + diameter.saturating_sub(text_width) / 2;
    let origin_y = top + diameter.saturating_sub(text_height) / 2;
    for (index, ch) in text.chars().enumerate() {
        let Some(rows) = glyph(ch) else { continue };
        let glyph_x = origin_x + index as u32 * (GLYPH_WIDTH + 1) * scale;
        for (row, bits) in rows.iter().enumerate() {
            for column in 0..GLYPH_WIDTH {
                if bits & (1 << (GLYPH_WIDTH - 1 - column)) == 0 {
                    continue;
                }
                for sy in 0..scale {
                    for sx in 0..scale {
                        let x = glyph_x + column * scale + sx;
                        let y = origin_y + row as u32 * scale + sy;
                        if x < width && y < height {
                            put_pixel(&mut out, width, x, y, GLYPH_RGBA);
                        }
                    }
                }
            }
        }
    }
    out
}

fn put_pixel(buffer: &mut [u8], width: u32, x: u32, y: u32, rgba: [u8; 4]) {
    let offset = ((y * width + x) * 4) as usize;
    buffer[offset..offset + 4].copy_from_slice(&rgba);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transparent(width: u32, height: u32) -> Vec<u8> {
        vec![0; (width * height * 4) as usize]
    }

    fn pixel(buffer: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * width + x) * 4) as usize;
        buffer[offset..offset + 4].try_into().unwrap()
    }

    #[test]
    fn badge_text_caps_at_99_plus() {
        assert_eq!(badge_text(0), None);
        assert_eq!(badge_text(7).as_deref(), Some("7"));
        assert_eq!(badge_text(99).as_deref(), Some("99"));
        assert_eq!(badge_text(100).as_deref(), Some("99+"));
        assert_eq!(badge_text(u32::MAX).as_deref(), Some("99+"));
    }

    #[test]
    fn zero_count_leaves_the_icon_untouched() {
        let base = transparent(32, 32);
        assert_eq!(compose_badge_icon(&base, 32, 32, 0), base);
    }

    #[test]
    fn positive_count_draws_badge_and_digits_in_the_bottom_right_only() {
        let base = transparent(32, 32);
        let badged = compose_badge_icon(&base, 32, 32, 5);
        assert_eq!(badged.len(), base.len());
        assert_eq!(pixel(&badged, 32, 0, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(&badged, 32, 31, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(&badged, 32, 0, 31), [0, 0, 0, 0]);

        let badge_pixels = badged.chunks(4).filter(|px| *px == BADGE_RGBA).count();
        let glyph_pixels = badged.chunks(4).filter(|px| *px == GLYPH_RGBA).count();
        assert!(badge_pixels > 0, "badge circle is drawn");
        assert!(glyph_pixels > 0, "digit is drawn");
        for (index, px) in badged.chunks(4).enumerate() {
            if px != [0, 0, 0, 0] {
                let (x, y) = (index as u32 % 32, index as u32 / 32);
                assert!(
                    x >= 12 && y >= 12,
                    "pixel ({x},{y}) outside the badge corner"
                );
            }
        }
    }

    #[test]
    fn glyph_pixels_are_whole_scale_blocks() {
        let size = 64;
        let badged = compose_badge_icon(&transparent(size, size), size, size, 1);
        let glyph_pixels = badged.chunks(4).filter(|px| *px == GLYPH_RGBA).count();
        // "1" lights 8 cells of the 3x5 grid; each cell is a full scale x scale block.
        assert_eq!(glyph_pixels % 8, 0);
        let scale_squared = glyph_pixels / 8;
        let scale = (scale_squared as f64).sqrt() as usize;
        assert_eq!(scale * scale, scale_squared);
        assert!(scale >= 2, "a 64px icon draws digits larger than one pixel");
    }

    #[test]
    fn mismatched_buffer_is_returned_unchanged() {
        let short = vec![1, 2, 3];
        assert_eq!(compose_badge_icon(&short, 32, 32, 4), short);
        assert_eq!(compose_badge_icon(&[], 0, 0, 4), Vec::<u8>::new());
    }
}
