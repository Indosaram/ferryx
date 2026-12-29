use ferryx_remote_gateway::remote::server::reference_image_thumbnail;
use image::{DynamicImage, ImageFormat, RgbImage};

fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
    let noise = RgbImage::from_fn(width, height, |x, y| {
        let value = (x * 7919 + y * 104_729).wrapping_mul(2_654_435_761);
        image::Rgb([(value >> 8) as u8, (value >> 16) as u8, (value >> 24) as u8])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(noise)
        .write_to(&mut out, format)
        .unwrap();
    out.into_inner()
}

#[test]
fn a_large_picture_is_previewed_and_a_small_or_unreadable_one_is_sent_whole() {
    for format in [ImageFormat::Png, ImageFormat::Jpeg] {
        let original = encoded(1600, 800, format);
        let preview = reference_image_thumbnail(&original).expect("preview");
        assert!(preview.len() < original.len());
        let preview = image::load_from_memory(&preview).unwrap();
        assert_eq!((preview.width(), preview.height()), (400, 200));
    }
    assert_eq!(
        reference_image_thumbnail(&encoded(300, 200, ImageFormat::Png)),
        None
    );
    assert_eq!(reference_image_thumbnail(b"not an image"), None);
}
