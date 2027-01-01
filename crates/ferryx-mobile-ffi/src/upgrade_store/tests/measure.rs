//! How long a take-over and a hand-over take with much data. Ignored: it prints, it does not judge.

use std::time::Instant;

use super::*;

#[test]
#[ignore = "a measurement"]
fn large_data() {
    let phone = Phone::new();
    let mut web = used_app();
    for index in 0..400 {
        let text = format!("draft {index} ").repeat(400);
        web.storage
            .insert(format!("ferryx.chatDraft.t{index}"), text);
    }
    for index in 0..8u8 {
        let key = format!("idb:ferryx.themeBackgrounds/large-{index}");
        web.blobs.insert(
            key,
            (format!("{{\"n\":{index}}}"), vec![index; 4 * 1024 * 1024]),
        );
    }
    let size: usize = web
        .exported()
        .iter()
        .map(|(key, value)| key.len() + value.len())
        .sum();
    println!(
        "MEASURE {} values, {size} bytes, 8 backgrounds of 4 MiB",
        web.exported().len()
    );
    let timed = |name: &str, work: &mut dyn FnMut()| {
        let start = Instant::now();
        work();
        println!("MEASURE {name}: {} ms", start.elapsed().as_millis());
    };
    timed("first copy of the page", &mut || {
        web.start(&phone.store()).unwrap()
    });
    web.edit(&[(DRAFT, Some("one change"))]);
    let start = Instant::now();
    for _ in 0..1000 {
        super::super::api::page_start(WebState::before_page(&phone));
        phone.store().web_state(Some("token-1")).unwrap();
    }
    // A thousandth of the milliseconds is microseconds.
    println!(
        "MEASURE the check before the app starts: {} us",
        start.elapsed().as_millis()
    );
    timed("copy after one change", &mut || {
        web.export(&phone.store()).unwrap()
    });
    timed("take over, backgrounds known", &mut || {
        phone.start_native(&web).unwrap()
    });
    timed("one change in the new app", &mut || {
        phone.native(&[(DRAFT, Some("x"))])
    });
    timed("hand over to the page", &mut || {
        web.start(&phone.store()).unwrap()
    });
    let other = Phone::new();
    web.mark = None;
    timed("take over from 1.4.0", &mut || {
        other.start_native(&web).unwrap()
    });
}
