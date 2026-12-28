use ferryx_vt::{CompressStep, HostTerminal, DEFAULT_SCROLLBACK_LINES, KITTY_IMAGE_STORAGE_LIMIT};
use fxsh::types::{Color, UiEventKind};
use proptest::prelude::*;
use session_core::replica::{diff, Replica, S_MAX};

fn text_of(r: &Replica, row: usize) -> String {
    r.screen[row]
        .cells
        .iter()
        .map(|c| {
            char::from_u32(c.codepoint)
                .filter(|_| c.codepoint != 0)
                .unwrap_or(' ')
        })
        .collect::<String>()
        .trim_end()
        .to_owned()
}

#[test]
fn printable_output_lands_on_screen_with_styles_and_links() {
    let mut t = HostTerminal::new(40, 6, 100);
    t.feed(b"plain \x1b[1;31mred\x1b[0m \x1b]8;;https://ex.com/a\x1b\\link\x1b]8;;\x1b\\");
    let r = &t.replica;
    assert_eq!(text_of(r, 0), "plain red link");
    let red = &r.screen[0].cells[6];
    assert_eq!(
        (red.codepoint, red.attrs & 1, red.fg),
        ('r' as u32, 1, Color::Indexed(1))
    );
    let link = r.screen[0].cells[10].hyperlink_id;
    assert_ne!(link, 0);
    assert_eq!(
        r.hyperlinks.get(&link).map(String::as_str),
        Some("https://ex.com/a")
    );
    assert_eq!((r.cursor.row, r.cursor.col), (0, 14));
}

#[test]
fn scrolled_rows_get_increasing_line_ids_and_eviction_keeps_order() {
    let mut t = HostTerminal::new(20, 3, 100);
    for i in 0..10 {
        t.feed(format!("line {i}\r\n").as_bytes());
    }
    let ids: Vec<u64> = t.replica.scrollback.iter().map(|(id, _)| *id).collect();
    assert!(ids.windows(2).all(|w| w[1] == w[0] + 1), "{ids:?}");
    let texts: Vec<String> = t
        .replica
        .scrollback
        .iter()
        .map(|(_, r)| {
            r.cells
                .iter()
                .map(|c| {
                    char::from_u32(c.codepoint)
                        .filter(|_| c.codepoint != 0)
                        .unwrap_or(' ')
                })
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect();
    assert_eq!(texts.last().map(String::as_str), Some("line 7"));
}

#[test]
fn eviction_from_the_front_keeps_line_ids_and_content_aligned() {
    // An explicit 10,000-line limit keeps engine eviction (not the S_MAX
    // trim) the only eviction in play; the default limit is covered below.
    let mut t = HostTerminal::new(80, 24, 10_000);
    let mut client = t.replica.clone();
    let mut rev = 0;
    let mut next = 0;
    while next < 40_000 {
        let prev = t.replica.clone();
        let mut chunk = String::new();
        for _ in 0..200 {
            chunk.push_str(&format!("line {next}\r\n"));
            next += 1;
        }
        let adv = t.feed(chunk.as_bytes());
        assert!(
            !adv.rewritten,
            "appending output is never a rewrite (up to line {next})"
        );
        let d = diff(&prev, &t.replica, 1, rev, rev + 1).expect("append-only");
        client.apply_delta(&d);
        rev += 1;
    }
    let sb = &t.replica.scrollback;
    assert_eq!(sb.len(), t.engine.scrollback_rows());
    assert!(
        sb.len() < 20_000,
        "the engine must have evicted rows: {}",
        sb.len()
    );
    assert!(
        sb.front().is_some_and(|(id, _)| *id > 10_000),
        "line ids of evicted rows are never reused"
    );
    assert!(sb
        .iter()
        .zip(sb.iter().skip(1))
        .all(|((a, _), (b, _))| *b == *a + 1));
    let last: String = sb
        .back()
        .unwrap()
        .1
        .cells
        .iter()
        .map(|c| {
            char::from_u32(c.codepoint)
                .filter(|_| c.codepoint != 0)
                .unwrap_or(' ')
        })
        .collect();
    assert_eq!(last.trim_end(), format!("line {}", next - 24));
    assert_eq!(
        fxsh::state_digest(&client.to_body()),
        fxsh::state_digest(&t.replica.to_body())
    );
}

#[test]
fn default_scrollback_is_fifty_thousand_lines() {
    assert_eq!(DEFAULT_SCROLLBACK_LINES, 50_000);
}

#[test]
fn wide_fifty_thousand_row_history_is_trimmed_to_s_max() {
    // 200 columns of wide glyphs per row: 50,000 such rows encode far beyond
    // S_MAX, so enforce_limit must evict the oldest replicated rows while the
    // engine still holds them.
    let mut t = HostTerminal::new(200, 24, DEFAULT_SCROLLBACK_LINES);
    let row = "\u{AC00}".repeat(100);
    let mut evicted_reported = false;
    let mut fed = 0;
    while fed < 50_000 {
        let mut chunk = String::new();
        for _ in 0..500 {
            chunk.push_str(&row);
            chunk.push_str("\r\n");
            fed += 1;
        }
        let adv = t.feed(chunk.as_bytes());
        evicted_reported |= adv
            .delta
            .as_ref()
            .is_some_and(|d| d.scrollback_evicted_before.is_some());
    }
    let encoded = fxsh::canonical_encode(&t.replica.to_body()).len();
    let retained = t.replica.scrollback.len();
    eprintln!(
        "ferryx-vt wide 50k: engine rows {} retained rows {retained} encoded {encoded} bytes",
        t.engine.scrollback_rows()
    );
    assert!(
        encoded <= S_MAX,
        "canonical_encode(S) = {encoded} exceeds S_MAX"
    );
    assert!(evicted_reported, "enforce_limit must report eviction");
    assert!(
        retained < t.engine.scrollback_rows(),
        "S_MAX trim keeps fewer rows than the engine"
    );
}

#[test]
fn compress_step_drains_without_changing_replicated_state() {
    let mut t = HostTerminal::new(80, 24, DEFAULT_SCROLLBACK_LINES);
    let mut input = String::new();
    for i in 0..20_000 {
        input.push_str(&format!(
            "line {i:06} repeated and compressible terminal history\r\n"
        ));
    }
    t.feed(input.as_bytes());
    let before = fxsh::state_digest(&t.replica.to_body());
    let mut last = CompressStep::Pending;
    for _ in 0..100_000 {
        last = t.compress_step();
        if last != CompressStep::Pending {
            break;
        }
    }
    assert_ne!(
        last,
        CompressStep::Pending,
        "incremental compression never completed"
    );
    // Output after compression reads compressed rows back transparently.
    let adv = t.feed(b"after compression\r\n");
    assert!(!adv.rewritten);
    assert_ne!(fxsh::state_digest(&t.replica.to_body()), before);
    let mut fresh = HostTerminal::new(80, 24, DEFAULT_SCROLLBACK_LINES);
    fresh.feed(input.as_bytes());
    fresh.feed(b"after compression\r\n");
    assert_eq!(
        t.replica
            .scrollback
            .iter()
            .map(|(_, r)| r.clone())
            .collect::<Vec<_>>(),
        fresh
            .replica
            .scrollback
            .iter()
            .map(|(_, r)| r.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(t.replica.screen, fresh.replica.screen);
}

#[test]
fn rewrites_are_reported() {
    type RewriteCase<'a> = (&'a str, &'a [u8], Option<(u16, u16)>);
    let cases: [RewriteCase<'_>; 4] = [
        ("ED3", b"\x1b[3J", None),
        ("RIS", b"\x1bc", None),
        ("alt screen", b"\x1b[?1049h", None),
        ("resize cols", b"", Some((30, 6))),
    ];
    for (name, seq, size) in cases {
        let mut t = HostTerminal::new(40, 6, 100);
        for i in 0..20 {
            t.feed(format!("row {i}\r\n").as_bytes());
        }
        let adv = match size {
            Some((c, r)) => t.resize(c, r),
            None => t.feed(seq),
        };
        assert!(
            adv.rewritten,
            "{name} must be reported as a scrollback rewrite"
        );
    }
    let mut t = HostTerminal::new(40, 6, 100);
    for i in 0..20 {
        t.feed(format!("row {i}\r\n").as_bytes());
    }
    assert!(
        !t.feed(b"more\r\n").rewritten,
        "plain scrolling is not a rewrite"
    );
}

#[test]
fn device_queries_produce_replies_and_osc_produces_ui_events() {
    let mut t = HostTerminal::new(40, 6, 100);
    let a = t.feed(b"\x1b[5n\x1b[6n");
    assert_eq!(a.vt_replies.concat(), b"\x1b[0n\x1b[1;1R".to_vec());
    let b = t.feed(b"\x07\x1b]52;c;aGVsbG8=\x07\x1b]777;notify;T;B\x07");
    let kinds: Vec<UiEventKind> = b.ui_events.iter().map(|e| e.kind.clone()).collect();
    assert!(kinds.contains(&UiEventKind::Bell));
    assert!(kinds
        .iter()
        .any(|k| matches!(k, UiEventKind::ClipboardWrite { text, .. } if text == "hello")));
    assert!(kinds.iter().any(
        |k| matches!(k, UiEventKind::Notification { title, body } if title == "T" && body == "B")
    ));
    let ids: Vec<u64> = b.ui_events.iter().map(|e| e.event_id).collect();
    assert_eq!(ids, (1..=ids.len() as u64).collect::<Vec<_>>());
}

#[test]
fn clipboard_write_is_answered_through_the_reply_callback() {
    // libghostty-vt 1.4 answers a committed OSC 5522 write with the status
    // the clipboard_write callback replied; a callback that never replies
    // is answered as EPERM.
    let mut t = HostTerminal::new(40, 6, 100);
    // Queued: text/plain "hello" is surfaced and replied SUCCESS -> DONE.
    let a = t.feed(b"\x1b]5522;type=write:id=7\x1b\\\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;aGVsbG8=\x1b\\\x1b]5522;type=wdata\x1b\\");
    assert!(a
        .ui_events
        .iter()
        .any(|e| matches!(&e.kind, UiEventKind::ClipboardWrite { text, .. } if text == "hello")));
    assert_eq!(
        a.vt_replies.concat(),
        b"\x1b]5522;type=write:status=DONE:id=7\x1b\\".to_vec()
    );
    // Denied: an empty commit has no text to queue, replied UNSUPPORTED -> ENOSYS.
    let b = t.feed(b"\x1b]5522;type=write:id=8\x1b\\\x1b]5522;type=wdata\x1b\\");
    assert!(b.ui_events.is_empty());
    assert_eq!(
        b.vt_replies.concat(),
        b"\x1b]5522;type=write:status=ENOSYS:id=8\x1b\\".to_vec()
    );
}

#[test]
fn kitty_image_storage_limit_is_set_explicitly() {
    assert_eq!(KITTY_IMAGE_STORAGE_LIMIT, 64 * 1024 * 1024);
    let mut t = HostTerminal::new(40, 6, 100);
    assert_eq!(t.engine.kitty_image_storage_limit(), Some(67_108_864));
    // The alternate screen has its own storage and carries the same limit.
    t.feed(b"\x1b[?1049h");
    assert_eq!(t.engine.kitty_image_storage_limit(), Some(67_108_864));
}

#[test]
fn title_modes_and_palette_are_extracted() {
    let mut t = HostTerminal::new(40, 6, 100);
    t.feed(
        b"\x1b]0;my title\x07\x1b[?2004h\x1b[?1h\x1b[?1006h\x1b[?1002h\x1b]4;1;rgb:12/34/56\x1b\\",
    );
    let r = &t.replica;
    assert_eq!(r.title, "my title");
    assert_ne!(r.modes.flags & (1 << 3), 0, "bracketed paste");
    assert_ne!(r.modes.flags & (1 << 1), 0, "app cursor keys");
    assert_eq!(r.modes.mouse_mode, fxsh::types::MouseMode::Button);
    assert_eq!(r.modes.mouse_encoding, fxsh::types::MouseEncoding::Sgr);
    assert_eq!(r.palette.overrides, vec![(1, (0x12, (0x34, 0x56)))]);
}

fn chunk() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => "[a-z ]{0,30}".prop_map(|s| s.into_bytes()),
        3 => Just(b"\r\n".to_vec()),
        1 => (0u8..8).prop_map(|c| format!("\x1b[3{c}m").into_bytes()),
        1 => Just(b"\x1b[0m".to_vec()),
        1 => (1u8..6, 1u8..30).prop_map(|(r, c)| format!("\x1b[{r};{c}H").into_bytes()),
        1 => Just(b"\x1b[2J".to_vec()),
        1 => Just(b"\x1b[K".to_vec()),
        1 => Just("e\u{301} \u{4e2d}\u{1f469}\u{200d}\u{1f4bb}".as_bytes().to_vec()),
        1 => (0u8..4).prop_map(|i| format!("\x1b]8;;https://e/{i}\x1b\\L{i}\x1b]8;;\x1b\\").into_bytes()),
        1 => Just(b"\x1b[3J".to_vec()),
        1 => Just(b"\x1b[?1049h".to_vec()),
        1 => Just(b"\x1b[?1049l".to_vec()),
        1 => (0u8..3).prop_map(|t| format!("\x1b]2;t{t}\x07").into_bytes()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(300), .. ProptestConfig::default() })]

    #[test]
    fn deltas_replicate_the_host_state(steps in prop::collection::vec((chunk(), prop::option::weighted(0.05, (20u16..60, 3u16..10))), 1..60)) {
        let mut t = HostTerminal::new(40, 6, 30);
        let mut client = t.replica.clone();
        let mut rev = 0;
        for (bytes, resize) in steps {
            let prev = t.replica.clone();
            let adv = match resize {
                Some((c, r)) => t.resize(c, r),
                None => t.feed(&bytes),
            };
            if adv.rewritten {
                client = t.replica.clone();
                rev += 1;
            } else {
                let mut d = adv.delta.clone().expect("a non-rewrite step carries its Delta");
                let oracle = diff(&prev, &t.replica, 1, rev, rev + 1).expect("an Appended step never rewrites scrollback");
                prop_assert_eq!(adv.changed, ferryx_vt::state_changed(&d));
                prop_assert_eq!(adv.changed, oracle.dirty_rows != vec![] || oracle.cursor.is_some() || oracle.modes.is_some() || oracle.palette.is_some() || oracle.title.is_some() || !oracle.hyperlinks_added.is_empty() || !oracle.scrollback_appended.is_empty() || oracle.scrollback_evicted_before.is_some());
                d.subscription_id = 1;
                d.base_revision = rev;
                d.new_revision = if adv.changed { rev + 1 } else { rev };
                client.apply_delta(&d);
                if adv.changed {
                    rev += 1;
                }
            }
            prop_assert_eq!(fxsh::state_digest(&client.to_body()), fxsh::state_digest(&t.replica.to_body()));
            let body = t.replica.to_body();
            let mut w = Vec::new();
            fxsh::Codec::enc(&body, &mut w);
            let back = <fxsh::types::SBody as fxsh::Codec>::dec(&mut fxsh::wire::Reader::new(&w));
            prop_assert!(back.is_ok(), "extracted S must satisfy the wire schema: {:?}", back.err());
        }
    }
}
