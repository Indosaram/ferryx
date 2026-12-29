use super::*;
use base64::Engine as _;

fn payload(name: &str, bytes: &[u8]) -> ReferenceFileStagePayload {
    ReferenceFileStagePayload {
        name: name.to_owned(),
        media_type: AttachmentMediaType::Png,
        size_bytes: bytes.len() as u64,
        content_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    }
}

fn heic(bytes: &[u8]) -> ReferenceFileStagePayload {
    ReferenceFileStagePayload {
        media_type: AttachmentMediaType::Heic,
        ..payload("IMG_0001.HEIC", bytes)
    }
}

fn temp() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ferryx-pane-files-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn no_png(_: &[u8], _: u64) -> Option<Converted> {
    None
}

fn stage(
    root: &Path,
    session: &str,
    client: &str,
    file: &ReferenceFileStagePayload,
) -> Result<ReferenceFileReceipt, Refused> {
    stage_in(root, session, client, file, None, no_png, false)
}

#[test]
fn a_session_folder_is_named_by_a_digest_never_by_the_session() {
    let root = Path::new("/r");
    let dir = session_dir(root, "../../etc");
    assert_eq!(dir.parent(), Some(root));
    assert_eq!(dir.file_name().unwrap().len(), 16);
    assert_ne!(session_dir(root, "a"), session_dir(root, "b"));
}

#[test]
fn staging_keeps_the_name_as_a_leaf_inside_the_session_folder_and_bounds_the_count() {
    let root = temp();
    let receipt = stage(&root, "default", "desktop", &payload("shot.png", b"PNG")).unwrap();
    let path = receipt
        .mention_text
        .trim_end()
        .trim_start_matches('@')
        .to_owned();
    assert!(path.starts_with(staging::REFERENCE_STAGING_DIR_NAME));
    assert!(path.ends_with("/shot.png"));
    assert!(session_dir(&root, "default").join(&path).is_file());
    for refused in ["../x.png", "a\"b.png"] {
        assert_eq!(
            stage(&root, "default", "desktop", &payload(refused, b"PNG")).unwrap_err(),
            Refused::Scope(ScopeErrorCode::InvalidRequest)
        );
    }
    for index in 1..MAX_PANE_FILES {
        stage(
            &root,
            "default",
            "desktop",
            &payload(&format!("{index}.png"), b"PNG"),
        )
        .unwrap();
    }
    assert_eq!(
        stage(&root, "default", "desktop", &payload("over.png", b"PNG")).unwrap_err(),
        Refused::Scope(ScopeErrorCode::PayloadTooLarge)
    );
    // Another session has its own room.
    stage(&root, "owner-2", "desktop", &payload("other.png", b"PNG")).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_image_no_agent_reads_is_converted_or_refused_by_its_type() {
    let root = temp();
    assert_eq!(
        stage(&root, "default", "phone-1", &heic(b"ftypheic")).unwrap_err(),
        Refused::Unreadable(AttachmentMediaType::Heic)
    );
    assert_eq!(
        unsent(&base_of(&root, "default")),
        (0, 0),
        "a refused type stages nothing"
    );

    // A decoder that fails leaves nothing behind either.
    assert_eq!(
        stage_in(
            &root,
            "default",
            "phone-1",
            &heic(b"ftypheic"),
            None,
            no_png,
            true
        )
        .unwrap_err(),
        Refused::Unreadable(AttachmentMediaType::Heic)
    );
    assert_eq!(unsent(&base_of(&root, "default")), (0, 0));

    let png = |_: &[u8], _: u64| {
        Some(Converted {
            bytes: b"\x89PNG converted".to_vec(),
            extension: "png",
        })
    };
    let receipt = stage_in(
        &root,
        "default",
        "phone-1",
        &heic(b"ftypheic"),
        None,
        png,
        true,
    )
    .unwrap();
    assert_eq!(receipt.receipt.media_type, AttachmentMediaType::Heic);
    let base = base_of(&root, "default");
    let text = format!("look {}", receipt.mention_text.trim_end());
    let local = agent_text_in(&base, &text);
    let converted = converted_path(
        &base.join(&receipt.receipt.attachment_id),
        "IMG_0001.HEIC",
        "png",
    );
    assert_eq!(local, format!("look {}", mention_of(&converted)));
    assert_eq!(std::fs::read(&converted).unwrap(), b"\x89PNG converted");
    // The converted copy is not counted against the upload bound, and is found back as the file.
    assert_eq!(unsent(&base), (1, 8));
    assert_eq!(
        mentions(&base, &local)
            .into_iter()
            .map(|mention| (mention.id, mention.name))
            .collect::<Vec<_>>(),
        vec![(
            receipt.receipt.attachment_id.clone(),
            "IMG_0001.HEIC".to_owned()
        )]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_converted_picture_fits_the_per_file_limit_or_is_refused_as_too_large() {
    let root = temp();
    let jpeg = |_: &[u8], max: u64| {
        assert_eq!(max, MAX_PANE_FILE_BYTES);
        Some(Converted {
            bytes: b"\xff\xd8 jpeg".to_vec(),
            extension: "jpg",
        })
    };
    let receipt = stage_in(
        &root,
        "default",
        "phone-1",
        &heic(b"ftypheic"),
        None,
        jpeg,
        true,
    )
    .unwrap();
    let base = base_of(&root, "default");
    let dir = base.join(&receipt.receipt.attachment_id);
    let local = agent_text_in(&base, receipt.mention_text.trim_end());
    let converted = converted_path(&dir, "IMG_0001.HEIC", "jpg");
    assert_eq!(local, mention_of(&converted));
    assert_eq!(
        mentions(&base, &local)
            .into_iter()
            .map(|mention| mention.name)
            .collect::<Vec<_>>(),
        vec!["IMG_0001.HEIC".to_owned()]
    );

    let oversized = |_: &[u8], max: u64| {
        Some(Converted {
            bytes: vec![0; usize::try_from(max).unwrap() + 1],
            extension: "jpg",
        })
    };
    assert_eq!(
        stage_in(
            &root,
            "owner-2",
            "phone-1",
            &heic(b"ftypheic"),
            None,
            oversized,
            true
        )
        .unwrap_err(),
        Refused::Scope(ScopeErrorCode::PayloadTooLarge)
    );
    assert_eq!(
        unsent(&base_of(&root, "owner-2")),
        (0, 0),
        "nothing is kept"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_waiting_message_naming_files_this_computer_lacks_is_found() {
    let root = temp();
    let receipt = stage(&root, "default", "desktop", &payload("a.png", b"PNG")).unwrap();
    let base = base_of(&root, "default");
    let id = receipt.receipt.attachment_id.clone();
    let here = agent_text_in(&base, &format!("see {}", receipt.mention_text.trim_end()));
    assert!(
        !names_missing_in(&root, "default", &here),
        "a local path that is here"
    );
    assert!(!names_missing_in(
        &root,
        "default",
        receipt.mention_text.trim_end()
    ));
    assert!(!names_missing_in(
        &root,
        "default",
        "plain text, @someone and .ferryx-reference-chat-files"
    ));

    let other = uuid::Uuid::new_v4();
    for stranded in [
        format!("see @/home/old/.ferryx-reference-chat-files/{id}/a.png please"),
        format!(r#"see @"C:\Users\Jane Doe\.ferryx-reference-chat-files\{id}\a.png" please"#),
        format!("see @.ferryx-reference-chat-files/{other}/a.png"),
        format!("{here} and @{}/{other}/b.png", base.display()),
    ] {
        assert!(names_missing_in(&root, "default", &stranded), "{stranded}");
    }
    assert!(
        names_missing_in(&root, "owner-2", receipt.mention_text.trim_end()),
        "another session's folder does not hold it"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_gif_is_passed_on_as_it_is() {
    let root = temp();
    let gif = ReferenceFileStagePayload {
        media_type: AttachmentMediaType::Gif,
        ..payload("anim.gif", b"GIF89a")
    };
    let receipt = stage(&root, "default", "desktop", &gif).unwrap();
    let base = base_of(&root, "default");
    let local = agent_text_in(&base, receipt.mention_text.trim_end());
    assert_eq!(
        local,
        mention_of(&base.join(&receipt.receipt.attachment_id).join("anim.gif"))
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_reload_takes_back_what_the_draft_names_and_lets_go_of_the_rest() {
    let root = temp();
    let kept = stage(&root, "default", "phone-1", &payload("kept.png", b"PNG")).unwrap();
    let dropped = stage(&root, "default", "phone-1", &payload("dropped.png", b"PNG")).unwrap();
    let other = stage(&root, "default", "desktop", &payload("other.png", b"PNG")).unwrap();
    let base = base_of(&root, "default");
    assert_eq!(unsent(&base).0, 3);
    let keep: HashSet<String> = [kept.receipt.attachment_id.clone()].into();
    let back = keep_in(&base, "phone-1", &keep);
    assert_eq!(back, vec![answer(&kept)]);
    assert!(!base.join(&dropped.receipt.attachment_id).exists());
    assert!(
        base.join(&other.receipt.attachment_id).exists(),
        "another client's file stays"
    );
    assert_eq!(unsent(&base).0, 2);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_sent_file_no_longer_counts_and_a_release_keeps_other_holders() {
    let root = temp();
    let receipt = stage(&root, "default", "desktop", &payload("a.png", b"PNG")).unwrap();
    let base = base_of(&root, "default");
    assert_eq!(unsent(&base), (1, 3));
    let dir = base.join(&receipt.receipt.attachment_id);
    std::fs::write(dir.join(SENT_MARKER), []).unwrap();
    std::fs::write(
        dir.join(staging::REFERENCE_STAGING_HELD_MARKER),
        "req-1\nreq-2\n",
    )
    .unwrap();
    assert_eq!(unsent(&base), (0, 0));
    assert!(keep_in(&base, "desktop", &HashSet::new()).is_empty());
    assert!(dir.exists(), "a sent file is not let go by a reload");
    release(&dir, |id| id != "req-1");
    assert_eq!(
        std::fs::read_to_string(dir.join(staging::REFERENCE_STAGING_HELD_MARKER)).unwrap(),
        "req-2\n"
    );
    release(&dir, |_| false);
    assert!(!dir.join(staging::REFERENCE_STAGING_HELD_MARKER).exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_composers_mention_becomes_the_local_path_and_stays_it() {
    let base = Path::new("/home/me/pane-files/abc/.ferryx-reference-chat-files");
    let id = uuid::Uuid::new_v4().to_string();
    let sent = format!("see @.ferryx-reference-chat-files/{id}/a.png please");
    let local = agent_text_in(base, &sent);
    // The local path uses this computer's separators (`\` on Windows); it is read back either way.
    assert_eq!(
        local,
        format!("see @{} please", base.join(&id).join("a.png").display())
    );
    assert_eq!(agent_text_in(base, &local), local);
    let named: Vec<_> = mentions(base, &local)
        .into_iter()
        .map(|m| (m.id, m.name))
        .collect();
    assert_eq!(named, vec![(id, "a.png".to_owned())]);
    assert!(names_files(&local));
    assert!(!names_files("plain text"));
}

#[test]
fn a_home_folder_with_a_space_is_quoted_and_read_back() {
    let base = Path::new("/Users/Jane Doe/.ferryx/pane-files/abc/.ferryx-reference-chat-files");
    let id = uuid::Uuid::new_v4().to_string();
    let sent = format!("see @.ferryx-reference-chat-files/{id}/a.png, then @.ferryx-reference-chat-files/{id}/a.png");
    let local = agent_text_in(base, &sent);
    let quoted = format!("@\"{}\"", base.join(&id).join("a.png").display());
    assert_eq!(local, format!("see {quoted}, then {quoted}"));
    assert_eq!(agent_text_in(base, &local), local);
    let named: Vec<_> = mentions(base, &local)
        .into_iter()
        .map(|m| (m.id, m.name))
        .collect();
    assert_eq!(
        named,
        vec![(id.clone(), "a.png".to_owned()), (id, "a.png".to_owned())]
    );
}

#[test]
fn a_windows_path_with_a_space_is_read_back() {
    let base = Path::new(r"C:\Users\Jane Doe\.ferryx\pane-files\abc\.ferryx-reference-chat-files");
    let id = uuid::Uuid::new_v4().to_string();
    let text = format!(
        r#"see @"{}\{id}\.ferryx-converted\IMG.HEIC.png" now"#,
        base.display()
    );
    let named: Vec<_> = mentions(base, &text)
        .into_iter()
        .map(|m| (m.id, m.name))
        .collect();
    assert_eq!(named, vec![(id, "IMG.HEIC".to_owned())]);
}

#[test]
fn named_files_are_read_only_from_this_sessions_folder() {
    let base = Path::new("/home/me/pane-files/abc/.ferryx-reference-chat-files");
    let id = uuid::Uuid::new_v4().to_string();
    let text = format!(
        "look @{}/{id}/a.png and @/elsewhere/.ferryx-reference-chat-files/{}/b.png and @{}/{id}/../x",
        base.display(),
        uuid::Uuid::new_v4(),
        base.display(),
    );
    let named: Vec<_> = mentions(base, &text)
        .into_iter()
        .map(|m| (m.id, m.name))
        .collect();
    assert_eq!(named, vec![(id, "a.png".to_owned())]);
}

#[test]
fn open_messages_keep_their_files_and_uncertain_ones_for_the_staging_age() {
    assert_eq!(keep_for(MessageState::Accepted), Keep::Open);
    assert_eq!(keep_for(MessageState::Typed), Keep::Open);
    assert_eq!(keep_for(MessageState::Uncertain), Keep::Uncertain);
    assert_eq!(keep_for(MessageState::Finished), Keep::Release);
    assert_eq!(keep_for(MessageState::Failed), Keep::Release);
    assert_eq!(keep_for(MessageState::Cancelled), Keep::Release);

    let dir = temp();
    let age = Duration::from_secs(60);
    let now = SystemTime::now();
    assert!(
        !uncertain_expired(&dir, "req-1", now, age),
        "first seen now"
    );
    assert!(uncertain_marker(&dir, "req-1").exists());
    assert!(!uncertain_expired(
        &dir,
        "req-1",
        now + Duration::from_secs(30),
        age
    ));
    assert!(uncertain_expired(
        &dir,
        "req-1",
        now + Duration::from_secs(120),
        age
    ));
    std::fs::write(dir.join(staging::REFERENCE_STAGING_HELD_MARKER), "req-1\n").unwrap();
    release(&dir, |_| false);
    assert!(
        !uncertain_marker(&dir, "req-1").exists(),
        "a released message's marker goes too"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn every_type_is_listed_and_only_converted_ones_depend_on_the_computer() {
    let types = accepted_types();
    for readable in [
        AttachmentMediaType::Png,
        AttachmentMediaType::Jpeg,
        AttachmentMediaType::Gif,
        AttachmentMediaType::Webp,
        AttachmentMediaType::Text,
        AttachmentMediaType::Pdf,
    ] {
        assert!(types.contains(&readable));
    }
    assert_eq!(
        types.contains(&AttachmentMediaType::Heic),
        convert::AVAILABLE
    );
}

/// Real rotated photos through this Mac's own decoder (finding C3-2): a HEIC, a JPEG and a TIFF
/// written by ImageIO with each EXIF orientation come out upright in their pixels, at their size,
/// with a TIFF's transparency kept in the PNG, and upright in the smaller JPEG too.
#[cfg(target_os = "macos")]
mod orientation {
    use std::ffi::c_void;

    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSData, NSDictionary, NSMutableData, NSNumber, NSString};

    type Ref = *const c_void;

    #[repr(C)]
    struct Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> Ref;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: Ref,
            bitmap_info: u32,
        ) -> Ref;
        fn CGBitmapContextCreateImage(context: Ref) -> Ref;
        fn CGContextDrawImage(context: Ref, rect: Rect, image: Ref);
        fn CGImageGetWidth(image: Ref) -> usize;
        fn CGImageGetHeight(image: Ref) -> usize;
    }

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        static kCGImagePropertyOrientation: &'static NSString;
        fn CGImageSourceCreateWithData(data: &NSData, options: Ref) -> Ref;
        fn CGImageSourceCreateImageAtIndex(source: Ref, index: usize, options: Ref) -> Ref;
        fn CGImageDestinationCreateWithData(
            data: &NSMutableData,
            kind: &NSString,
            count: usize,
            options: Ref,
        ) -> Ref;
        fn CGImageDestinationAddImage(
            destination: Ref,
            image: Ref,
            properties: &NSDictionary<NSString, AnyObject>,
        );
        fn CGImageDestinationFinalize(destination: Ref) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(object: Ref);
    }

    /// A Core Foundation object this test created, released when dropped.
    struct Owned(Ref);

    impl Owned {
        fn new(object: Ref) -> Self {
            assert!(
                !object.is_null(),
                "a Core Graphics or ImageIO call returned nothing"
            );
            Self(object)
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: UB category: FFI boundary UB.
            // Runtime invariant: `self.0` is a non-null object returned by a Create call, owned
            // by this value alone and released exactly once.
            unsafe { CFRelease(self.0) }
        }
    }

    /// `kCGImageAlphaPremultipliedLast`: RGBA bytes.
    const RGBA: u32 = 1;
    const W: usize = 64;
    const H: usize = 32;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Color {
        Red,
        Green,
        Blue,
        White,
        Clear,
    }

    impl Color {
        fn rgba(self) -> [u8; 4] {
            match self {
                Color::Red => [255, 0, 0, 255],
                Color::Green => [0, 255, 0, 255],
                Color::Blue => [0, 0, 255, 255],
                Color::White => [255, 255, 255, 255],
                Color::Clear => [0, 0, 0, 0],
            }
        }

        fn nearest(pixel: &[u8]) -> Color {
            if pixel[3] < 128 {
                return Color::Clear;
            }
            [Color::Red, Color::Green, Color::Blue, Color::White]
                .into_iter()
                .min_by_key(|color| {
                    color
                        .rgba()
                        .iter()
                        .zip(pixel)
                        .map(|(want, got)| (i32::from(*want) - i32::from(*got)).pow(2))
                        .sum::<i32>()
                })
                .expect("four colors")
        }
    }

    /// The stored picture, before its orientation: red, green above blue, `corner`.
    fn stored(x: usize, y: usize, corner: Color) -> Color {
        match (x < W / 2, y < H / 2) {
            (true, true) => Color::Red,
            (false, true) => Color::Green,
            (true, false) => Color::Blue,
            (false, false) => corner,
        }
    }

    /// The stored pixel an upright viewer shows at `(x, y)` for EXIF `orientation`.
    fn shown_from(orientation: i32, x: usize, y: usize) -> (usize, usize) {
        match orientation {
            1 => (x, y),
            2 => (W - 1 - x, y),
            3 => (W - 1 - x, H - 1 - y),
            4 => (x, H - 1 - y),
            5 => (y, x),
            6 => (y, H - 1 - x),
            7 => (W - 1 - y, H - 1 - x),
            8 => (W - 1 - y, x),
            other => panic!("no EXIF orientation {other}"),
        }
    }

    fn bitmap(pixels: &mut [u8], width: usize, height: usize) -> (Owned, Owned) {
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: `pixels` holds `width * height` RGBA pixels and outlives the
        // returned context in every caller; the color space is released after the context.
        unsafe {
            let space = Owned::new(CGColorSpaceCreateDeviceRGB());
            let context = Owned::new(CGBitmapContextCreate(
                pixels.as_mut_ptr().cast(),
                width,
                height,
                8,
                width * 4,
                space.0,
                RGBA,
            ));
            (context, space)
        }
    }

    /// The stored picture written as `kind` (a type identifier) with EXIF `orientation`.
    fn photo(kind: &str, orientation: i32, corner: Color) -> Vec<u8> {
        let mut pixels: Vec<u8> = (0..W * H)
            .flat_map(|at| stored(at % W, at / W, corner).rgba())
            .collect();
        let (context, _space) = bitmap(&mut pixels, W, H);
        let out = NSMutableData::new();
        let value = NSNumber::new_i32(orientation);
        let value: &AnyObject = &value;
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: the context, image, destination and data are live for the calls;
        // `kCGImagePropertyOrientation` is an ImageIO constant that lives for the process.
        let written = unsafe {
            let image = Owned::new(CGBitmapContextCreateImage(context.0));
            let destination = Owned::new(CGImageDestinationCreateWithData(
                &out,
                &NSString::from_str(kind),
                1,
                std::ptr::null(),
            ));
            let properties = NSDictionary::from_slices(&[kCGImagePropertyOrientation], &[value]);
            CGImageDestinationAddImage(destination.0, image.0, &properties);
            CGImageDestinationFinalize(destination.0)
        };
        assert!(written, "{kind} could not be written on this Mac");
        out.to_vec()
    }

    /// The pixels of `bytes` as stored, ignoring any orientation tag: (width, height, RGBA).
    fn pixels_of(bytes: &[u8]) -> (usize, usize, Vec<u8>) {
        let data = NSData::with_bytes(bytes);
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: `data` is live for the source's creation; the source and image are
        // owned by the guards for the rest of the block.
        let (image, width, height) = unsafe {
            let source = Owned::new(CGImageSourceCreateWithData(&data, std::ptr::null()));
            let image = Owned::new(CGImageSourceCreateImageAtIndex(
                source.0,
                0,
                std::ptr::null(),
            ));
            let (width, height) = (CGImageGetWidth(image.0), CGImageGetHeight(image.0));
            (image, width, height)
        };
        let mut pixels = vec![0; width * height * 4];
        let (context, _space) = bitmap(&mut pixels, width, height);
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            width: width as f64,
            height: height as f64,
        };
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: the context draws into `pixels`, which outlives it; `image` is live.
        unsafe { CGContextDrawImage(context.0, rect, image.0) };
        drop(context);
        (width, height, pixels)
    }

    /// `bytes` shows the stored picture upright for `orientation` in its own pixels.
    /// `corner` is None where the converted type cannot keep that quadrant (JPEG and clear).
    fn assert_upright(bytes: &[u8], orientation: i32, corner: Option<Color>, what: &str) {
        let (width, height, pixels) = pixels_of(bytes);
        let size = if orientation >= 5 { (H, W) } else { (W, H) };
        assert_eq!((width, height), size, "{what}: upright size");
        for y in [height / 4, height * 3 / 4] {
            for x in [width / 4, width * 3 / 4] {
                let (sx, sy) = shown_from(orientation, x, y);
                let want = if sx >= W / 2 && sy >= H / 2 {
                    match corner {
                        Some(corner) => corner,
                        None => continue,
                    }
                } else {
                    stored(sx, sy, Color::White)
                };
                let at = (y * width + x) * 4;
                assert_eq!(
                    Color::nearest(&pixels[at..at + 4]),
                    want,
                    "{what}: pixel ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn a_rotated_photo_comes_out_upright_at_its_size_with_its_transparency() {
        for (kind, corner) in [
            ("public.heic", Color::White),
            ("public.jpeg", Color::White),
            ("public.tiff", Color::Clear),
        ] {
            for orientation in 1..=8 {
                let what = format!("{kind} orientation {orientation}");
                let photo = photo(kind, orientation, corner);
                let png = super::convert::to_readable(&photo, u64::MAX)
                    .unwrap_or_else(|| panic!("{what}: not converted"));
                assert_eq!(png.extension, "png", "{what}");
                assert_upright(
                    &png.bytes,
                    orientation,
                    Some(corner),
                    &format!("{what} as PNG"),
                );
                // Below the PNG's size the JPEG attempts are made; the smallest comes back.
                let limit = png.bytes.len() as u64 - 1;
                let jpeg = super::convert::to_readable(&photo, limit)
                    .unwrap_or_else(|| panic!("{what}: no JPEG"));
                assert_eq!(jpeg.extension, "jpg", "{what}");
                let kept = Some(corner).filter(|corner| *corner != Color::Clear);
                assert_upright(&jpeg.bytes, orientation, kept, &format!("{what} as JPEG"));
            }
        }
    }
}
