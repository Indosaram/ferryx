//! Two apps on one phone: `WebApp` stands for 1.4.0, the bridge and the rollback build, whose state is
//! its own storage; the new app is the store itself.

use std::collections::HashMap;
use std::sync::Arc;

use ferryx_attach_core::generate_attach_identity;

use super::disk::crash;
use super::document::PageSession;
use super::*;
use crate::attach_bridge::{check_pin, prove_direct_route, test_machine, NativeDirectProbeRequest};

mod page_server;
mod pages;
mod sequence;

const ORIGIN_KEY: &str = "ferryx.account.tokenOrigin";
const IDENTITY: &str = "ferryx.account.identity";
const LAST_TARGET: &str = "ferryx.account.last_target.v2.https%3A%2F%2Frelay.scope";
const DRAFT: &str = "ferryx.chatDraft.thread";
const HOSTS: &str = "ferryx_remote_hosts";
const APPEARANCE: &str = "ferryx.settings.appearance";
const BACKGROUND: &str = "idb:ferryx.themeBackgrounds/theme-1";
const PIN: &str = "ferryx.account.machine_attach_key_pin.m1";

#[derive(Default)]
struct Keystore {
    secrets: HashMap<String, Vec<u8>>,
    error: Option<KeystoreError>,
}

#[derive(Clone)]
struct Phone {
    dir: Arc<tempfile::TempDir>,
    keystore: Arc<Mutex<Keystore>>,
}

impl MailPlatform for Phone {
    fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
        Ok(self.dir.path().to_path_buf())
    }

    fn exclude_from_backup(&self, _directory: &Path) -> Result<(), KeystoreError> {
        Ok(())
    }

    fn load(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError> {
        let keystore = self.keystore.lock().unwrap();
        match &keystore.error {
            Some(error) => Err(error.clone()),
            None => Ok(keystore.secrets.get(name).cloned().map(Zeroizing::new)),
        }
    }

    fn store(&self, name: &str, secret: &[u8; 32]) -> Result<(), KeystoreError> {
        let mut keystore = self.keystore.lock().unwrap();
        keystore.secrets.insert(name.to_string(), secret.to_vec());
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<(), KeystoreError> {
        let mut keystore = self.keystore.lock().unwrap();
        keystore.secrets.remove(name);
        // A malformed entry is gone once it was deleted.
        keystore.error = None;
        Ok(())
    }
}

impl Phone {
    fn new() -> Self {
        Self {
            dir: Arc::new(tempfile::tempdir().unwrap()),
            keystore: Arc::default(),
        }
    }

    /// The store as a newly started process sees it.
    fn store(&self) -> UpgradeStore {
        UpgradeStore::new(Box::new(self.clone())).unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(DIRECTORY).join(name)
    }

    fn attach_dir(&self) -> PathBuf {
        self.dir.path().join("attach")
    }

    fn values(&self) -> BTreeMap<String, String> {
        self.store().entries().unwrap()
    }

    /// The new app starts, with the hidden page of the old origin when it asks for it.
    fn start_native(&self, web: &WebApp) -> ImportReport {
        let store = self.store();
        if store.open_native().unwrap().needs_web_export {
            let (merge, _) = store.sync_web(web.exported(), &web.page()).unwrap();
            for key in merge.wanted_blobs {
                let (value, bytes) = &web.blobs[&key];
                store
                    .put_blob(Writer::Web, key, value.clone(), bytes)
                    .unwrap();
            }
        }
        store.finish_import(&self.attach_dir(), false).unwrap()
    }

    fn native(&self, changes: &[(&str, Option<&str>)]) {
        self.store().record(Writer::Native, owned(changes)).unwrap();
    }
}

fn sent(changes: &[(&str, Option<&str>)]) -> Vec<PageChange> {
    owned(changes)
        .into_iter()
        .map(|(key, value)| PageChange {
            key,
            value,
            base: None,
        })
        .collect()
}

fn owned(changes: &[(&str, Option<&str>)]) -> Vec<Change> {
    changes
        .iter()
        .map(|(key, value)| (key.to_string(), value.map(str::to_string)))
        .collect()
}

/// The web app: localStorage and IndexedDB, and the cursor it keeps beside them.
#[derive(Clone, Default)]
struct WebApp {
    storage: BTreeMap<String, String>,
    blobs: BTreeMap<String, (String, Vec<u8>)>,
    cursor: Option<String>,
    session: Option<PageSession>,
    held: Option<String>,
}

impl WebApp {
    fn page(&self) -> Page {
        Page {
            cursor: self.cursor.clone(),
            session: self.session,
            held: self.held.clone(),
        }
    }

    fn exported(&self) -> BTreeMap<String, String> {
        let mut all = self.storage.clone();
        all.extend(
            self.blobs
                .iter()
                .map(|(key, (value, _))| (key.clone(), value.clone())),
        );
        all
    }

    /// A change in 1.4.0, or one whose export did not happen.
    fn change(&mut self, changes: &[(&str, Option<&str>)]) {
        for (key, value) in changes {
            match value {
                Some(value) => self.storage.insert(key.to_string(), value.to_string()),
                None => self.storage.remove(*key),
            };
        }
    }

    /// The bridge or the rollback build starts.
    fn start(&mut self, phone: &Phone) {
        self.try_start(&phone.store()).unwrap();
    }

    fn try_start(&mut self, store: &UpgradeStore) -> Result<(), StoreError> {
        let (merge, cursor) = store.sync_web(self.exported(), &self.page())?;
        for (key, value) in merge.apply {
            match (keys::scope(&key), value) {
                (Some(KeyScope::Blob), Some(value)) => {
                    let bytes = store.blob(&key)?.expect("a stored background");
                    self.blobs.insert(key, (value, bytes));
                }
                (Some(KeyScope::Blob), None) => {
                    self.blobs.remove(&key);
                }
                (_, Some(value)) => {
                    self.storage.insert(key, value);
                }
                (_, None) => {
                    self.storage.remove(&key);
                }
            }
        }
        self.cursor = Some(cursor);
        self.session = None;
        for key in merge.wanted_blobs {
            let (value, bytes) = self.blobs[&key].clone();
            self.cursor = Some(store.put_blob(Writer::Web, key, value, &bytes)?);
        }
        Ok(())
    }

    /// A change in the running bridge, which exports it.
    fn use_bridge(&mut self, phone: &Phone, changes: &[(&str, Option<&str>)]) {
        self.change(changes);
        self.cursor = Some(
            phone
                .store()
                .record_web(&self.page(), sent(changes))
                .unwrap(),
        );
        self.session = None;
    }

    fn sign_in(&mut self, token: &str) {
        self.change(&session(token, &identity(token)));
    }
}

fn identity(token: &str) -> String {
    format!(r#"{{"tokenHash":"{token}-hash","origin":"https://relay","accountId":"account-1"}}"#)
}

fn session<'a>(token: &'a str, identity: &'a str) -> [(&'a str, Option<&'a str>); 3] {
    [
        (TOKEN_KEY, Some(token)),
        (ORIGIN_KEY, Some("https://relay")),
        (IDENTITY, Some(identity)),
    ]
}

fn attach_key() -> (AttachIdentity, String) {
    let identity = generate_attach_identity();
    let value = format!(
        r#"{{"publicKey":"{}","privateKey":"{}"}}"#,
        identity.public_key, identity.private_key
    );
    (identity, value)
}

fn pin(epoch: &str, key: &str) -> String {
    format!(r#"{{"enrollmentEpoch":"{epoch}","attachPublicKey":"{key}"}}"#)
}

/// A phone used with 1.4.0: signed in, paired, with a draft, a theme and its background.
fn used_app() -> WebApp {
    let mut web = WebApp::default();
    web.sign_in("token-1");
    let (_, key) = attach_key();
    web.change(&[
        (ATTACH_KEY, Some(&key)),
        (HOSTS, Some(r#"{"hosts":[{"hostId":"h1"}]}"#)),
        ("ferryx_remote_token_h1", Some("device-token")),
        (PIN, Some(&pin("3", "machine-key"))),
        ("ferryx.vaultApprover", Some(r#"{"id":"approver-1"}"#)),
        (DRAFT, Some(r#"{"text":"half a sentence"}"#)),
        (APPEARANCE, Some(r#"{"theme":"theme-1"}"#)),
        (LAST_TARGET, Some("machine m1")),
    ]);
    web.blobs.insert(
        BACKGROUND.to_string(),
        (r#"{"size":3}"#.to_string(), b"png".to_vec()),
    );
    web
}

fn assert_same(phone: &Phone, web: &WebApp) {
    assert!(phone.values() == web.exported(), "the values differ");
    for (key, (_, bytes)) in &web.blobs {
        assert_eq!(phone.store().blob(key).unwrap().as_ref(), Some(bytes));
    }
}

fn storage_error(kind: &str) -> StoreError {
    StoreError::Storage {
        kind: kind.to_string(),
    }
}

#[test]
fn the_bridge_hands_everything_to_the_new_app() {
    let phone = Phone::new();
    let mut web = used_app();
    let before = web.exported();
    web.start(&phone);
    assert!(web.exported() == before, "the export changed the web app");
    phone.store().settle_web(true).unwrap();
    assert!(!phone.store().open_native().unwrap().needs_web_export);

    let report = phone.start_native(&WebApp::default());
    assert_eq!(
        report,
        ImportReport {
            already_imported: false,
            signed_in: true,
            attach_key: AttachKeyState::Valid,
            pins: 1,
            pins_pending: false,
            web_waiting: false,
            web_given_up: false,
        }
    );
    assert_same(&phone, &web);
    assert!(phone.start_native(&WebApp::default()).already_imported);
}

#[test]
fn a_user_without_the_bridge_is_taken_over_from_the_old_origin_once() {
    let phone = Phone::new();
    let web = used_app();
    let report = phone.start_native(&web);
    assert!(report.signed_in && !report.already_imported);
    assert_same(&phone, &web);
    assert!(!phone.store().open_native().unwrap().needs_web_export);
}

#[test]
fn only_listed_keys_are_kept_whoever_sends_them() {
    let phone = Phone::new();
    let mut web = used_app();
    web.change(&[
        ("ferryx.projects", Some("desktop")),
        ("ferryx.account.entitlement:https://relay", Some("cache")),
        ("somebody.else", Some("x")),
        ("ferryx.chatDraft.", Some("no thread")),
    ]);
    web.start(&phone);
    for key in ["ferryx.projects", "somebody.else"] {
        phone.native(&[(key, Some("x"))]);
        assert!(web.storage.contains_key(key), "{key} was touched");
    }
    let stored = phone.values();
    assert!(stored.keys().all(|key| keys::scope(key).is_some()));
    assert_eq!(stored.len(), used_app().exported().len());
}

/// 1.4.0, bridge, new, rollback, new, with a change to one key at every step.
#[test]
fn the_latest_change_wins_through_the_whole_round_trip() {
    let phone = Phone::new();
    let mut web = used_app();
    web.change(&[(DRAFT, Some("1.4.0"))]);

    web.start(&phone);
    web.use_bridge(&phone, &[(DRAFT, Some("bridge")), (HOSTS, Some("bridge"))]);

    phone.start_native(&web);
    assert_eq!(phone.values()[DRAFT], "bridge");
    phone.native(&[
        (DRAFT, Some("new")),
        (APPEARANCE, None),
        ("ferryx_remote_token_h2", Some("paired in the new app")),
    ]);
    phone
        .store()
        .put_blob(Writer::Native, BACKGROUND.into(), "new".into(), b"new png")
        .unwrap();

    web.start(&phone);
    assert_eq!(web.storage[DRAFT], "new");
    assert_eq!(web.storage[HOSTS], "bridge");
    assert!(!web.storage.contains_key(APPEARANCE));
    assert_eq!(
        web.storage["ferryx_remote_token_h2"],
        "paired in the new app"
    );
    assert_eq!(web.blobs[BACKGROUND].1, b"new png");
    assert_same(&phone, &web);
    web.use_bridge(
        &phone,
        &[(DRAFT, Some("rollback")), (APPEARANCE, Some("dark"))],
    );

    phone.start_native(&WebApp::default());
    assert_same(&phone, &web);
    assert_eq!(phone.values()[DRAFT], "rollback");
}

/// 1.4.0 put over the bridge by hand changes localStorage and leaves the cursor as it was.
#[test]
fn changes_of_an_app_without_the_exporter_are_not_undone() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    web.change(&[(DRAFT, None), (HOSTS, Some("1.4.0 again"))]);
    web.change(&[(TOKEN_KEY, None), (ORIGIN_KEY, None), (IDENTITY, None)]);
    web.start(&phone);
    let stored = phone.values();
    assert_eq!(stored[HOSTS], "1.4.0 again");
    assert!(!stored.contains_key(DRAFT) && !stored.contains_key(TOKEN_KEY));
}

/// WebKit writes localStorage some time later, so a killed app can come back with older values.
#[test]
fn values_local_storage_lost_come_back_from_the_store() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    let on_disk = web.clone();
    web.use_bridge(&phone, &[(TOKEN_KEY, Some("rotated")), (DRAFT, Some("a"))]);
    web.use_bridge(&phone, &[(DRAFT, Some("ab"))]);

    let mut web = on_disk;
    web.start(&phone);
    assert_eq!(web.storage[TOKEN_KEY], "rotated");
    assert_eq!(web.storage[DRAFT], "ab");
}

#[test]
fn a_change_that_was_never_exported_is_newer_than_the_store() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    web.change(&[(DRAFT, Some("typed before the crash"))]);
    // The bridge died in front of the user, so the new app looks at the old origin once more.
    assert!(phone.store().open_native().unwrap().needs_web_export);
    phone.start_native(&web);
    assert_eq!(phone.values()[DRAFT], "typed before the crash");
}

#[test]
fn a_missing_attach_key_or_background_is_restored_not_deleted() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    let whole = web.exported();
    web.storage.remove(ATTACH_KEY);
    web.blobs.clear();
    web.start(&phone);
    assert!(web.exported() == whole);

    let mut removed = web.clone();
    removed.blobs.clear();
    phone
        .store()
        .record(Writer::Web, owned(&[(BACKGROUND, None)]))
        .unwrap();
    assert_eq!(phone.store().blob(BACKGROUND).unwrap(), None);
    assert_eq!(std::fs::read_dir(phone.file(BLOBS)).unwrap().count(), 0);
}

#[test]
fn an_account_signed_out_in_the_new_app_never_returns() {
    let phone = Phone::new();
    let web = used_app();
    phone.start_native(&web);
    phone.native(&[(TOKEN_KEY, None)]);
    let stored = phone.values();
    for key in [TOKEN_KEY, ORIGIN_KEY, IDENTITY, LAST_TARGET] {
        assert!(!stored.contains_key(key), "{key}");
    }
    assert_eq!(
        stored[DRAFT], web.storage[DRAFT],
        "a draft is not the account"
    );

    // localStorage still has the token, once with its cursor and once without.
    for cursor in [
        None,
        Some(
            phone
                .store()
                .load(&mut phone.store().lock().unwrap())
                .unwrap()
                .cursor(),
        ),
    ] {
        let mut rollback = web.clone();
        rollback.cursor = cursor;
        rollback.change(&[(
            "ferryx.account.preferred_session.v2.x",
            Some("never exported"),
        )]);
        rollback.start(&phone);
        for key in [
            TOKEN_KEY,
            ORIGIN_KEY,
            IDENTITY,
            LAST_TARGET,
            "ferryx.account.preferred_session.v2.x",
        ] {
            assert!(!rollback.storage.contains_key(key), "{key} stayed");
        }
        assert!(!phone.values().contains_key(TOKEN_KEY));
    }
}

#[test]
fn a_signed_out_token_is_refused_even_after_the_store_was_lost() {
    let phone = Phone::new();
    let mut web = used_app();
    let old = web.clone();
    web.start(&phone);
    web.use_bridge(&phone, &[(TOKEN_KEY, Some("rotated"))]);
    phone.start_native(&web);
    phone.native(&[(TOKEN_KEY, None)]);
    std::fs::write(phone.file(STORE_FILE), b"damaged").unwrap();

    // Both the last token and the one before it.
    for mut rollback in [web, old] {
        rollback.start(&phone);
        assert!(!rollback.storage.contains_key(TOKEN_KEY));
        assert!(!rollback.storage.contains_key(IDENTITY));
        assert!(!phone.values().contains_key(TOKEN_KEY));
        assert_eq!(phone.values()[HOSTS], rollback.storage[HOSTS]);
    }
}

#[test]
fn signing_in_again_supersedes_the_sign_out() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    phone.start_native(&web);
    phone.native(&[(TOKEN_KEY, None)]);
    phone.native(&session("token-2", &identity("token-2")));
    assert_eq!(phone.values()[TOKEN_KEY], "token-2");

    web.start(&phone);
    assert_eq!(web.storage[TOKEN_KEY], "token-2");
    assert_eq!(web.storage[IDENTITY], identity("token-2"));

    // The same in the bridge: out, and in again.
    web.use_bridge(
        &phone,
        &[(TOKEN_KEY, None), (ORIGIN_KEY, None), (IDENTITY, None)],
    );
    assert!(!phone.values().contains_key(IDENTITY));
    let next = identity("token-3");
    web.use_bridge(&phone, &session("token-3", &next));
    phone.start_native(&web);
    assert_eq!(phone.values()[TOKEN_KEY], "token-3");
    phone.native(&[(TOKEN_KEY, Some("token-1"))]);
    assert_eq!(
        phone.values()[TOKEN_KEY],
        "token-3",
        "an ended session came back"
    );
}

#[test]
fn a_session_is_never_mixed_from_two_accounts() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    phone.native(&[
        (TOKEN_KEY, Some("new-token")),
        (IDENTITY, Some("new-identity")),
    ]);
    // Only the origin was changed in the web app after its last export.
    web.change(&[(ORIGIN_KEY, Some("https://other"))]);
    web.start(&phone);
    assert_eq!(web.storage[TOKEN_KEY], "new-token");
    assert_eq!(web.storage[IDENTITY], "new-identity");
    assert_eq!(web.storage[ORIGIN_KEY], "https://relay");
}

/// Ends the process at every crash point of `work`, then lets `recover` start again.
fn at_every_crash_point(
    prepare: impl Fn() -> (Phone, WebApp),
    work: impl Fn(&Phone, &mut WebApp) -> Result<(), StoreError>,
    recover: impl Fn(&Phone, &mut WebApp, u32),
) {
    for point in 0.. {
        assert!(point < 500, "the work never finishes");
        let (phone, mut web) = prepare();
        if !crash::at(point, || work(&phone, &mut web)) {
            assert!(point > 5, "only {point} crash points");
            return;
        }
        recover(&phone, &mut web, point);
    }
}

#[test]
fn a_crash_anywhere_in_the_export_loses_nothing() {
    at_every_crash_point(
        || (Phone::new(), used_app()),
        |phone, web| web.try_start(&phone.store()),
        |phone, web, point| {
            let kept = used_app();
            // Its own storage is as it was, and either app can go on from here.
            assert_eq!(web.storage.len(), kept.storage.len(), "point {point}");
            let mut bridge = web.clone();
            phone.start_native(web);
            assert_same(phone, web);
            bridge.start(phone);
            assert_same(phone, &bridge);
        },
    );
}

#[test]
fn a_crash_anywhere_in_the_import_ends_in_one_import() {
    at_every_crash_point(
        || (Phone::new(), used_app()),
        |phone, web| {
            let store = phone.store();
            if store.open_native()?.needs_web_export {
                let (merge, _) = store.sync_web(web.exported(), &Page::default())?;
                for key in merge.wanted_blobs {
                    let (value, bytes) = web.blobs[&key].clone();
                    store.put_blob(Writer::Web, key, value, &bytes)?;
                }
            }
            store.finish_import(&phone.attach_dir(), false).map(drop)
        },
        |phone, web, point| {
            let report = phone.start_native(web);
            assert!(report.signed_in, "point {point}");
            assert_same(phone, web);
            assert!(phone.start_native(&WebApp::default()).already_imported);
            assert_eq!(
                check_pin(&phone.attach_dir(), "m1", "3", "another-key"),
                Err(BridgeError::MachineKeyChanged),
                "point {point}"
            );
        },
    );
}

#[test]
fn a_crash_anywhere_in_a_sign_out_leaves_one_whole_session_or_none() {
    at_every_crash_point(
        || {
            let phone = Phone::new();
            let mut web = used_app();
            web.start(&phone);
            phone.start_native(&web);
            (phone, web)
        },
        |phone, _| {
            phone
                .store()
                .record(Writer::Native, owned(&[(TOKEN_KEY, None)]))
                .map(drop)
        },
        |phone, web, point| {
            let stored = phone.values();
            let session: Vec<bool> = [TOKEN_KEY, ORIGIN_KEY, IDENTITY]
                .iter()
                .map(|key| stored.contains_key(*key))
                .collect();
            assert!(
                session == [true; 3] || session == [false; 3],
                "point {point}: {session:?}"
            );
            // What the new app shows after the crash is also what the rollback build gets.
            web.start(phone);
            assert_eq!(web.storage.contains_key(TOKEN_KEY), session[0]);
        },
    );
}

#[test]
fn a_crash_while_a_background_is_replaced_keeps_a_whole_one() {
    at_every_crash_point(
        || {
            let phone = Phone::new();
            let mut web = used_app();
            web.start(&phone);
            (phone, web)
        },
        |phone, _| {
            phone
                .store()
                .put_blob(Writer::Native, BACKGROUND.into(), "2".into(), b"second")
                .map(drop)
        },
        |phone, _, point| {
            let expected: &[u8] = if phone.values()[BACKGROUND] == "2" {
                b"second"
            } else {
                b"png"
            };
            let bytes = phone.store().blob(BACKGROUND).unwrap();
            assert_eq!(bytes.as_deref(), Some(expected), "point {point}");
            phone
                .store()
                .put_blob(Writer::Native, BACKGROUND.into(), "3".into(), b"third")
                .unwrap();
            assert_eq!(std::fs::read_dir(phone.file(BLOBS)).unwrap().count(), 1);
        },
    );
}

#[test]
fn every_damaged_or_cut_store_is_set_aside_and_sign_in_is_shown() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    let whole = std::fs::read(phone.file(STORE_FILE)).unwrap();
    let mut damaged: Vec<Vec<u8>> = (0..64).map(|length| whole[..length].to_vec()).collect();
    damaged.push(whole[..whole.len() / 2].to_vec());
    damaged.push(whole[..whole.len() - 1].to_vec());
    for position in [0, 7, 20, 40, whole.len() - 1] {
        let mut flipped = whole.clone();
        flipped[position] ^= 1;
        damaged.push(flipped);
    }
    // Format 0 never shipped.
    let mut older = whole.clone();
    older[7] = 0;
    damaged.push(older);

    for bytes in damaged {
        std::fs::write(phone.file(STORE_FILE), &bytes).unwrap();
        let opened = phone.store().open_native();
        // Flipping the low format byte can only make a format that is not 1.
        assert_eq!(
            opened,
            Ok(Opened {
                needs_web_export: false,
                unreadable: true,
            })
        );
        assert_eq!(std::fs::read(phone.file(UNREADABLE_FILE)).unwrap(), bytes);
        let report = phone
            .store()
            .finish_import(&phone.attach_dir(), false)
            .unwrap();
        assert!(!report.signed_in);

        // The bridge still has everything itself, and exports it again.
        std::fs::write(phone.file(STORE_FILE), &bytes).unwrap();
        let mut bridge = web.clone();
        bridge.start(&phone);
        assert!(bridge.exported() == web.exported());
        assert_same(&phone, &bridge);
    }
}

#[test]
fn a_store_of_a_newer_build_is_refused_and_unchanged() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    let mut newer = std::fs::read(phone.file(STORE_FILE)).unwrap();
    newer[6..8].copy_from_slice(&(disk::FORMAT + 1).to_be_bytes());
    std::fs::write(phone.file(STORE_FILE), &newer).unwrap();
    let store = phone.store();
    let before = web.exported();
    assert_eq!(store.open_native(), Err(StoreError::NewerFormat));
    assert_eq!(
        store.finish_import(&phone.attach_dir(), false),
        Err(StoreError::NewerFormat)
    );
    assert_eq!(web.try_start(&store), Err(StoreError::NewerFormat));
    assert_eq!(
        store.record(Writer::Web, owned(&[(TOKEN_KEY, None)])),
        Err(StoreError::NewerFormat)
    );
    assert!(web.exported() == before, "the bridge lost data");
    assert_eq!(std::fs::read(phone.file(STORE_FILE)).unwrap(), newer);
    assert!(!phone.file(UNREADABLE_FILE).exists());
}

/// An older build of the same format has fewer fields, a newer one more. Both are kept.
#[test]
fn documents_with_fewer_or_more_fields_are_read_and_nothing_is_dropped() {
    let phone = Phone::new();
    let key = Zeroizing::new([7u8; 32]);
    MailPlatform::store(&phone, KEY_NAME, &key).unwrap();
    phone.store().settle_web(true).unwrap();
    let document = format!(
        r#"{{"storeId":"s","generation":4,"later":{{"a":1}},
            "records":{{"{DRAFT}":{{"generation":4,"writer":"web","value":"d","alsoLater":true}}}}}}"#
    );
    let sealed = disk::seal(&key, STORE_FILE, document.as_bytes()).unwrap();
    std::fs::write(phone.file(STORE_FILE), sealed).unwrap();

    phone.native(&[(DRAFT, Some("e"))]);
    let sealed = std::fs::read(phone.file(STORE_FILE)).unwrap();
    let plaintext = disk::unseal(&key, STORE_FILE, &sealed).unwrap();
    let written: serde_json::Value = serde_json::from_slice(&plaintext).unwrap();
    assert_eq!(written["later"]["a"], 1);
    assert_eq!(written["generation"], 5);
    assert_eq!(written["records"][DRAFT]["alsoLater"], true);
    assert_eq!(written["records"][DRAFT]["value"], "e");
}

#[test]
fn a_locked_keystore_changes_nothing_and_a_lost_key_means_signing_in() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone);
    let whole = std::fs::read(phone.file(STORE_FILE)).unwrap();
    let fail = |error| phone.keystore.lock().unwrap().error = error;

    fail(Some(KeystoreError::Unavailable("locked".into())));
    assert_eq!(phone.store().open_native(), Err(StoreError::KeyUnavailable));
    assert_eq!(
        web.try_start(&phone.store()),
        Err(StoreError::KeyUnavailable)
    );
    assert_eq!(std::fs::read(phone.file(STORE_FILE)).unwrap(), whole);
    fail(None);
    assert!(phone.values().contains_key(TOKEN_KEY));

    fail(Some(KeystoreError::Malformed));
    let opened = phone.store().open_native().unwrap();
    assert!(opened.unreadable && !opened.needs_web_export);
    assert_eq!(std::fs::read(phone.file(UNREADABLE_FILE)).unwrap(), whole);
    assert!(!phone.start_native(&web).signed_in);
}

#[test]
fn an_attach_key_of_two_halves_is_reported() {
    let phone = Phone::new();
    let mut web = used_app();
    let (one, _) = attach_key();
    let (other, _) = attach_key();
    let mixed = format!(
        r#"{{"publicKey":"{}","privateKey":"{}"}}"#,
        one.public_key, other.private_key
    );
    web.change(&[(ATTACH_KEY, Some(&mixed))]);
    assert_eq!(phone.start_native(&web).attach_key, AttachKeyState::Invalid);
    assert_eq!(phone.store().attach_identity(), Ok(None));
}

#[test]
fn a_pin_the_new_app_replaced_is_not_put_back() {
    let phone = Phone::new();
    let web = used_app();
    let dir = phone.attach_dir();
    // The native pin file already has a key of a later enrollment.
    attach_bridge::record_pin(&dir, "m1", "4", "newer-key").unwrap();
    assert_eq!(phone.start_native(&web).pins, 0);
    assert_eq!(
        check_pin(&dir, "m1", "4", "machine-key"),
        Err(BridgeError::MachineKeyChanged)
    );
    attach_bridge::clear_pin(&dir, "m1").unwrap();
    phone.start_native(&web);
    assert_eq!(check_pin(&dir, "m1", "4", "any-key"), Ok(()));
}

#[tokio::test]
async fn the_imported_key_opens_a_paired_machine_and_a_changed_host_key_is_refused() {
    let machine = generate_attach_identity();
    let (phone_key, value) = attach_key();
    let address = test_machine::spawn(machine.clone(), "m1", "3", |_| async {}).await;
    let phone = Phone::new();
    let mut web = used_app();
    web.change(&[
        (ATTACH_KEY, Some(&value)),
        (PIN, Some(&pin("3", &machine.public_key))),
    ]);
    phone.start_native(&web);

    let identity = phone.store().attach_identity().unwrap().unwrap();
    assert_eq!(identity, phone_key);
    let request = |key: &str| NativeDirectProbeRequest {
        origin: format!("ws://{address}"),
        machine_id: "m1".to_string(),
        enrollment_epoch: "3".to_string(),
        machine_attach_public_key: key.to_string(),
        timeout_ms: 10_000,
    };
    let dir = phone.attach_dir();
    let proven = prove_direct_route(&dir, &identity, &request(&machine.public_key)).await;
    assert_eq!(
        proven.unwrap().machine_attach_public_key,
        machine.public_key
    );

    let changed = generate_attach_identity().public_key;
    assert_eq!(
        prove_direct_route(&dir, &identity, &request(&changed)).await,
        Err(BridgeError::MachineKeyChanged)
    );
}

#[test]
fn no_secret_is_in_a_file_an_error_or_debug_output() {
    let phone = Phone::new();
    let secret = "s3cr3t-token";
    let mut web = used_app();
    web.sign_in(secret);
    web.start(&phone);
    phone.start_native(&web);
    phone.native(&[(TOKEN_KEY, None)]);
    let mut directories = vec![phone.dir.path().join(DIRECTORY)];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            for text in [secret, "half a sentence", "device-token", "account-1"] {
                let found = bytes
                    .windows(text.len())
                    .any(|part| part == text.as_bytes());
                assert!(!found, "{text} is in {}", path.display());
            }
        }
    }

    let entry = api::StoreEntry {
        key: TOKEN_KEY.to_string(),
        value: Some(secret.to_string()),
    };
    let snapshot = api::WebSnapshot {
        cursor: None,
        session: None,
        held: Some(secret.to_string()),
        entries: vec![entry.clone()],
    };
    let change = api::PageEntry {
        key: TOKEN_KEY.to_string(),
        value: Some(secret.to_string()),
        base: Some(secret.to_string()),
    };
    let path = phone.file("missing/file");
    let errors = [
        StoreError::from(std::fs::write(&path, secret).unwrap_err()),
        StoreError::from(KeystoreError::Unavailable(secret.to_string())),
        StoreError::from(MailKeyError::Storage(secret.to_string())),
        StoreError::NewerFormat,
        StoreError::InvalidRequest,
    ];
    assert_eq!(errors[0], storage_error("NotFound"));
    let mut printed = vec![
        format!("{entry:?}"),
        format!("{snapshot:?}"),
        format!("{change:?}"),
    ];
    printed.extend(
        errors
            .iter()
            .flat_map(|error| [format!("{error:?}"), error.to_string()]),
    );
    for text in printed {
        assert!(
            !text.contains("s3cr3t") && !text.contains("missing"),
            "{text}"
        );
    }
}
