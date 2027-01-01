//! A page whose launch sync failed, a page whose storage is gone, and a page that cannot be read.

use super::*;

const SESSION_ONE: &str = "token-1";

/// The new app took over from the bridge, signed in again and changed things; the rollback build then
/// starts and its sync fails, so its page runs on what it last had.
fn stale_page() -> (Phone, WebApp) {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    phone.start_native(&web);
    phone.native(&session("token-2", &identity("token-2")));
    phone.native(&[
        (DRAFT, Some("newer draft")),
        (HOSTS, Some("with the new host")),
    ]);
    (phone, web)
}

fn change(key: &str, value: Option<&str>, base: Option<&str>) -> PageChange {
    PageChange {
        key: key.to_string(),
        value: value.map(str::to_string),
        base: base.map(str::to_string),
    }
}

fn restart(phone: &Phone, web: &WebApp) -> WebApp {
    let mut next = web.clone();
    next.start(phone);
    next
}

#[test]
fn a_page_cannot_change_what_it_has_not_seen() {
    let (phone, web) = stale_page();
    let old_hosts = web.storage[HOSTS].clone();
    phone
        .store()
        .record_web(
            &web.page(),
            vec![
                change(DRAFT, None, Some("half a sentence")),
                change(HOSTS, Some("without the new host"), Some(&old_hosts)),
            ],
        )
        .unwrap();
    assert_eq!(phone.values()[DRAFT], "newer draft");
    assert_eq!(phone.values()[HOSTS], "with the new host");
    let web = restart(&phone, &web);
    assert_eq!(web.storage[DRAFT], "newer draft");
}

#[test]
fn a_page_that_saw_the_value_can_change_it() {
    let (phone, web) = stale_page();
    let seen = change(DRAFT, Some("and more"), Some("newer draft"));
    phone.store().record_web(&web.page(), vec![seen]).unwrap();
    assert_eq!(phone.values()[DRAFT], "and more");
}

#[test]
fn a_sign_out_ends_only_the_session_the_page_held() {
    for late_merge in [false, true] {
        let (phone, mut web) = stale_page();
        web.change(&[(TOKEN_KEY, None), (ORIGIN_KEY, None), (IDENTITY, None)]);
        web.session = Some(PageSession::SignedOut);
        web.held = Some(SESSION_ONE.to_string());
        if late_merge {
            phone.store().sync_web(web.exported(), &web.page()).unwrap();
        } else {
            let ended = vec![
                change(TOKEN_KEY, None, Some(SESSION_ONE)),
                change(ORIGIN_KEY, None, None),
                change(IDENTITY, None, None),
            ];
            phone.store().record_web(&web.page(), ended).unwrap();
        }
        assert_eq!(phone.values()[TOKEN_KEY], "token-2");
        assert_eq!(phone.values()[IDENTITY], identity("token-2"));
        // The one it held is over for good.
        let mut old = used_app();
        old.start(&phone);
        assert_eq!(old.storage[TOKEN_KEY], "token-2");
        phone.native(&[(TOKEN_KEY, None)]);
        let mut old = used_app();
        old.start(&phone);
        assert!(!old.storage.contains_key(TOKEN_KEY));
    }
}

/// The new app's sign-in kept the origin, which the page therefore has seen. It still belongs to the
/// session that stays.
#[test]
fn a_sign_out_of_another_session_takes_nothing_from_the_stored_one() {
    let (phone, mut web) = stale_page();
    web.change(&[(TOKEN_KEY, None), (ORIGIN_KEY, None), (IDENTITY, None)]);
    let old_identity = identity(SESSION_ONE);
    let ended = vec![
        change(TOKEN_KEY, None, Some(SESSION_ONE)),
        change(ORIGIN_KEY, None, Some("https://relay")),
        change(IDENTITY, None, Some(&old_identity)),
    ];
    phone.store().record_web(&web.page(), ended).unwrap();
    let values = phone.values();
    assert_eq!(values[TOKEN_KEY], "token-2");
    assert_eq!(
        values.get(ORIGIN_KEY).map(String::as_str),
        Some("https://relay")
    );
    assert_eq!(values[IDENTITY], identity("token-2"));
}

#[test]
fn a_sign_out_of_the_stored_session_counts_without_a_cursor() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    web.cursor = None;
    web.change(&[(TOKEN_KEY, None), (ORIGIN_KEY, None), (IDENTITY, None)]);
    web.session = Some(PageSession::SignedOut);
    web.held = Some(SESSION_ONE.to_string());
    phone.store().sync_web(web.exported(), &web.page()).unwrap();
    assert!(!phone.values().contains_key(TOKEN_KEY));
}

#[test]
fn a_sign_in_on_a_page_that_had_no_sync_is_the_newest_session() {
    let (phone, mut web) = stale_page();
    phone.native(&[(TOKEN_KEY, None)]);
    web.sign_in("token-3");
    web.session = Some(PageSession::SignedIn);
    // The page is killed before it can send anything; the mark it kept is all that is left.
    let web = restart(&phone, &web);
    assert_eq!(web.storage[TOKEN_KEY], "token-3");
    assert_eq!(phone.values()[TOKEN_KEY], "token-3");
    assert_eq!(phone.values()[IDENTITY], identity("token-3"));
}

#[test]
fn a_fresh_attach_key_does_not_replace_the_admitted_one() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    let admitted = web.storage[ATTACH_KEY].clone();
    let (_, fresh) = attach_key();

    web.cursor = None;
    web.change(&[(ATTACH_KEY, Some(&fresh))]);
    let sent = vec![change(ATTACH_KEY, Some(&fresh), None)];
    phone.store().record_web(&web.page(), sent).unwrap();
    assert_eq!(phone.values()[ATTACH_KEY], admitted);
    let web = restart(&phone, &web);
    assert_eq!(web.storage[ATTACH_KEY], admitted);
}

/// After 16 changes the removal that made a key is out of its history.
#[test]
fn emptied_storage_deletes_nothing_however_often_a_key_changed() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    for round in 0..40 {
        let text = format!("text {round}");
        web.use_bridge(&phone, &[(DRAFT, Some(&text))]);
        let token = format!("token-1-{round}");
        web.use_bridge(&phone, &session(&token, &identity(&token)));
    }
    let all = phone.values();

    let mut emptied = WebApp::default();
    emptied.start(&phone);
    assert!(phone.values() == all && emptied.storage[DRAFT] == "text 39");

    phone.store().settle_web(false).unwrap();
    phone.start_native(&WebApp::default());
    assert!(phone.values() == all);

    // Nor does an old cursor make a missing value a removal it never saw.
    let mut old = WebApp {
        cursor: web.cursor.clone(),
        ..WebApp::default()
    };
    web.use_bridge(&phone, &[(DRAFT, Some("text 40"))]);
    old.start(&phone);
    assert_eq!(old.storage[DRAFT], "text 40");
}

fn start_unread(phone: &Phone) -> ImportReport {
    let store = phone.store();
    assert!(store.open_native().unwrap().needs_web_export);
    store.finish_import(&phone.attach_dir(), true).unwrap()
}

#[test]
fn an_unreadable_old_origin_is_tried_again_and_then_taken() {
    let phone = Phone::new();
    let web = used_app();
    let report = start_unread(&phone);
    assert!(report.web_waiting);
    assert!(!report.signed_in && !report.already_imported);
    // What the user does meanwhile is newer than the page of the old app.
    phone.native(&[(HOSTS, Some("chosen while waiting"))]);
    let report = phone.start_native(&web);
    assert!(!report.web_waiting && !report.web_given_up);
    assert!(report.signed_in && !report.already_imported);
    assert_eq!(phone.values()[HOSTS], "chosen while waiting");
    assert_eq!(phone.values()[DRAFT], web.storage[DRAFT]);
    assert!(!phone.store().open_native().unwrap().needs_web_export);
}

#[test]
fn a_session_of_the_new_app_outlives_a_late_import() {
    for signed_in_page in [None, Some(PageSession::SignedIn)] {
        for signs_out in [false, true] {
            let phone = Phone::new();
            let mut web = used_app();
            web.session = signed_in_page;
            start_unread(&phone);
            phone.native(&session("token-2", &identity("token-2")));
            if signs_out {
                phone.native(&[(TOKEN_KEY, None)]);
            }
            phone.start_native(&web);
            let values = phone.values();
            let expected = (!signs_out).then(|| "token-2".to_string());
            assert_eq!(values.get(TOKEN_KEY), expected.as_ref());
            // What the old page kept for its account does not join another session.
            assert!(!values.contains_key(LAST_TARGET));
        }
    }
}

#[test]
fn a_page_signed_out_before_the_import_stays_signed_out() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    web.change(&[(TOKEN_KEY, None), (ORIGIN_KEY, None), (IDENTITY, None)]);
    web.session = Some(PageSession::SignedOut);
    let report = start_unread(&phone);
    // The stored session may be over, and the report says so.
    assert!(report.signed_in && report.web_waiting);
    assert!(!phone.start_native(&web).signed_in);
}

#[test]
fn an_old_origin_that_can_never_be_read_is_given_up() {
    let phone = Phone::new();
    for _ in 1..WEB_ATTEMPTS {
        assert!(start_unread(&phone).web_waiting);
    }
    assert!(start_unread(&phone).web_given_up);
    assert!(!phone.store().open_native().unwrap().needs_web_export);
    // The rollback build marks its page again, and gets as many attempts.
    used_app().start(&phone);
    assert!(start_unread(&phone).web_waiting);
}

#[test]
fn an_unreadable_pin_file_waits_and_is_not_replaced() {
    let phone = Phone::new();
    let web = used_app();
    let file = phone.attach_dir().join("machine-attach-pins.json");
    std::fs::create_dir_all(phone.attach_dir()).unwrap();
    std::fs::write(&file, b"{ damaged").unwrap();
    for _ in 0..2 {
        let report = phone.start_native(&web);
        assert!(report.signed_in && report.pins_pending);
        assert_eq!(report.pins, 0);
        assert_eq!(std::fs::read(&file).unwrap(), b"{ damaged");
    }
    std::fs::remove_file(&file).unwrap();
    let report = phone.start_native(&web);
    assert!(!report.pins_pending);
    assert_eq!(report.pins, 1);
}
