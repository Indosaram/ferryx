//! Two apps on one phone: `WebApp` is the page of 1.4.0, the bridge and the rollback build and starts
//! by the rules of `ui/src/remote/upgradeSnapshot.ts`; the new app is the store itself.

use std::sync::Arc;

use super::disk::crash;
use super::*;
use crate::attach_bridge::{check_pin, prove_direct_route, test_machine, NativeDirectProbeRequest};
use crate::car_bridge::credentials::CachedDeviceToken;
use ferryx_attach_core::generate_attach_identity;

mod measure;
mod page_server;
mod sequence;

const ORIGIN_KEY: &str = "ferryx.account.tokenOrigin";
const IDENTITY: &str = "ferryx.account.identity";
const LAST_TARGET: &str = "ferryx.account.last_target.v2.https%3A%2F%2Frelay.scope";
const DRAFT: &str = "ferryx.chatDraft.thread";
const HOSTS: &str = "ferryx_remote_hosts";
const APPEARANCE: &str = "ferryx.settings.appearance";
const BACKGROUND: &str = "idb:ferryx.themeBackgrounds/theme-1";
const QUEUE: &str = "ferryx.referenceChat.queue:h1|s1";
const PIN: &str = "ferryx.account.machine_attach_key_pin.m1";

#[derive(Default)]
struct Keystore {
    secrets: HashMap<String, Vec<u8>>,
    error: Option<KeystoreError>,
    no_directory: bool,
}

#[derive(Clone)]
struct Phone {
    dir: Arc<tempfile::TempDir>,
    keystore: Arc<Mutex<Keystore>>,
}

impl MailPlatform for Phone {
    fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
        if self.keystore.lock().unwrap().no_directory {
            return Err(KeystoreError::Unavailable("locked".into()));
        }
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
        let phone = self.clone();
        let phone_key = move || {
            crash::point()?;
            Ok(PhoneKey {
                attach_dir: phone.attach_dir(),
                car: phone.car(),
            })
        };
        UpgradeStore::new(Box::new(self.clone()), Box::new(phone_key)).unwrap()
    }

    fn car(&self) -> CarStore {
        CarStore::dir(self.dir.path())
    }

    /// The car connected, and its token was given to the key the core has now.
    fn use_car(&self) -> AttachIdentity {
        let key = attach_bridge::load_or_generate_identity(&self.attach_dir()).unwrap();
        self.car()
            .upsert_device_token(CachedDeviceToken {
                machine_id: "m1".into(),
                enrollment_epoch: "3".into(),
                device_token: "car-token".into(),
                relay_origin: "https://relay".into(),
                machine_attach_public_key: "machine-key".into(),
            })
            .unwrap();
        key
    }

    fn core_key(&self) -> AttachIdentity {
        attach_bridge::load_or_generate_identity(&self.attach_dir()).unwrap()
    }

    fn damage_core_key(&self, bytes: &[u8]) {
        std::fs::write(self.attach_dir().join("attach-identity.json"), bytes).unwrap();
    }

    /// No file can be read or written below a file. The result undoes it.
    fn lock_core_key(&self) -> impl FnOnce() {
        let (directory, aside) = (self.attach_dir(), self.dir.path().join("attach-aside"));
        std::fs::rename(&directory, &aside).unwrap();
        std::fs::write(&directory, b"").unwrap();
        move || {
            std::fs::remove_file(&directory).unwrap();
            std::fs::rename(&aside, &directory).unwrap();
        }
    }

    fn car_tokens(&self) -> usize {
        self.car().load_device_tokens().unwrap().tokens.len()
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

    /// The new app starts and may read the old storage.
    fn start_native(&self, web: &WebApp) -> Result<(), StoreError> {
        let store = self.store();
        if store.open_native()?.ready {
            return Ok(());
        }
        let page = web.copy();
        for key in store.plan_take_over(Some(&page))?.wanted_blobs {
            let (value, bytes) = &web.blobs[&key];
            store.stage_blob(key, value.clone(), bytes)?;
        }
        store.take_over(Some(&page), TakeOverChoice::Nothing)
    }

    fn native(&self, changes: &[(&str, Option<&str>)]) {
        self.store().record(owned(changes)).unwrap();
    }

    fn fail_keystore(&self, error: Option<KeystoreError>) {
        self.keystore.lock().unwrap().error = error;
    }
}

fn owned(changes: &[(&str, Option<&str>)]) -> Vec<Change> {
    changes
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.map(str::to_string)))
        .collect()
}

/// The page's own storage.
#[derive(Clone, Default)]
struct WebApp {
    storage: BTreeMap<String, String>,
    blobs: BTreeMap<String, (String, Vec<u8>)>,
    mark: Option<(Uuid, u64)>,
    unread: Databases,
}

impl WebApp {
    fn attach_key(&self) -> AttachIdentity {
        parse_attach_key(&self.storage[ATTACH_KEY]).unwrap()
    }

    fn exported(&self) -> BTreeMap<String, String> {
        let blobs = self
            .blobs
            .iter()
            .map(|(key, (value, _))| (key.clone(), value.clone()));
        let mut all: BTreeMap<String, String> =
            self.storage.clone().into_iter().chain(blobs).collect();
        all.retain(|key, _| keys::scope(key).is_some() && !self.unread.holds(key));
        all
    }

    fn copy(&self) -> PageCopy {
        PageCopy {
            id: self.mark.map(|(id, _)| id),
            edit: self.mark.map_or(0, |(_, edit)| edit),
            entries: self.exported(),
            unread: self.unread,
        }
    }

    /// 1.4.0 changes its storage.
    fn change(&mut self, changes: &[(&str, Option<&str>)]) {
        for (key, value) in changes {
            match value {
                Some(value) => self
                    .storage
                    .insert((*key).to_string(), (*value).to_string()),
                None => self.storage.remove(*key),
            };
        }
    }

    fn sign_in(&mut self, token: &str) {
        self.change(&session(token, &identity(token)));
    }

    /// The bridge raises its mark first.
    fn edit(&mut self, changes: &[(&str, Option<&str>)]) {
        if let Some((_, edit)) = &mut self.mark {
            *edit += 1;
        }
        self.change(changes);
    }

    fn export(&self, store: &UpgradeStore) -> Result<(), StoreError> {
        for key in store.export_web(self.copy(), false)? {
            let (value, bytes) = &self.blobs[&key];
            store.stage_blob(key, value.clone(), bytes)?;
        }
        assert!(store.export_web(self.copy(), false)?.is_empty());
        Ok(())
    }

    /// Starts the bridge. An error is the blocking notice; the page has not started then.
    fn start(&mut self, store: &UpgradeStore) -> Result<(), StoreError> {
        mark_pending(&store.directory)?;
        let token = self.storage.get(TOKEN_KEY).cloned();
        let state = store.web_state(token.as_deref())?;
        let current = self.owns(&state);
        match state.owner {
            "none" => {
                // Also a mark of an earlier start, as 1.4.0 can have changed the page since.
                let (id, edit) = self.mark.unwrap_or((Uuid::new_v4(), 0));
                self.mark = Some((id, edit + 1));
                // The page is the truth; its copy may fail.
                return ignore_lock(self.export(store));
            }
            "web" if current => {
                // 1.4.0 can have changed the page without raising the number.
                if let Some((_, edit)) = &mut self.mark {
                    *edit += 1;
                }
                if state.ended {
                    self.storage.retain(|key, _| {
                        !matches!(
                            keys::scope(key),
                            Some(KeyScope::Session | KeyScope::Account)
                        )
                    });
                }
                return ignore_lock(self.export(store));
            }
            "unknown" => return Err(StoreError::Unreadable),
            _ => {}
        }
        let handover = store.begin_web(self.copy())?;
        self.mark = None;
        crash::point()?;
        self.storage.clear();
        self.blobs.clear();
        for (key, value) in handover.entries {
            crash::point()?;
            if let Some(bytes) = store.blob(&key)? {
                self.blobs.insert(key, (value, bytes));
            } else {
                self.storage.insert(key, value);
            }
        }
        self.mark = Some((handover.id, handover.edit));
        crash::point()?;
        store.commit_web(handover.id, Databases::default())
    }

    /// Whether the page is the truth, as `owns` in `upgradeSnapshot.ts`.
    fn owns(&self, state: &WebState) -> bool {
        let marked = self
            .mark
            .is_some_and(|(id, edit)| state.id == Some(id.to_string()) && edit >= state.edit);
        state.owner == "none" || (state.owner == "web" && marked)
    }

    /// Starts while the store gives no answer: only what the shell read says whose the data is.
    fn start_unanswered(&mut self, shell: &WebState) -> bool {
        let owns = self.owns(shell);
        if owns {
            let (id, edit) = self.mark.unwrap_or((Uuid::new_v4(), 0));
            self.mark = Some((id, edit + 1));
        }
        owns
    }

    /// The explicit choice after a failed start: the older data of this phone.
    fn start_older(&mut self, store: &UpgradeStore) -> Result<(), StoreError> {
        let bytes = self.blobs.clone();
        let entries = store.older_data(self.exported())?;
        self.mark = None;
        self.storage = entries
            .iter()
            .filter(|(key, _)| !bytes.contains_key(*key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.blobs = bytes;
        self.mark = Some((Uuid::new_v4(), 0));
        for key in store.export_web(self.copy(), true)? {
            let (value, bytes) = &self.blobs[&key];
            store.stage_blob(key, value.clone(), bytes)?;
        }
        store.export_web(self.copy(), true).map(drop)
    }
}

/// A copy that fails does not hold up the page. A crash does.
fn ignore_lock(result: Result<(), StoreError>) -> Result<(), StoreError> {
    match result {
        Err(StoreError::KeyUnavailable | StoreError::NewerFormat) => Ok(()),
        result => result,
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

fn owner(phone: &Phone) -> &'static str {
    phone.store().web_state(None).unwrap().owner
}

/// A phone the new app owns, and the page the bridge left.
fn native_phone() -> (Phone, WebApp) {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    phone.start_native(&web).unwrap();
    (phone, web)
}

#[test]
fn every_owner_has_all_earlier_changes() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    assert_same(&phone, &web);
    web.edit(&[(DRAFT, Some("bridge")), (HOSTS, None)]);
    web.export(&phone.store()).unwrap();
    web.edit(&[(APPEARANCE, Some("not exported"))]);

    phone.start_native(&web).unwrap();
    assert_eq!(owner(&phone), "native");
    assert_same(&phone, &web);
    phone.native(&[(DRAFT, Some("new app")), (HOSTS, Some("h2"))]);
    phone
        .store()
        .put_blob(BACKGROUND.into(), "new".into(), b"new png")
        .unwrap();

    web.start(&phone.store()).unwrap();
    assert_eq!(owner(&phone), "web");
    assert_same(&phone, &web);
    assert_eq!(web.storage[DRAFT], "new app");
    assert_eq!(web.blobs[BACKGROUND].1, b"new png");
    web.edit(&[(DRAFT, Some("rollback"))]);

    phone.start_native(&web).unwrap();
    assert_eq!(phone.values()[DRAFT], "rollback");
    assert_eq!(phone.values()[HOSTS], "h2");
}

#[test]
fn the_new_app_reads_1_4_0_directly_and_never_twice() {
    let phone = Phone::new();
    let mut web = used_app();
    phone.start_native(&web).unwrap();
    assert_same(&phone, &web);
    web.change(&[(DRAFT, Some("later in the old app"))]);
    let before = phone.values();
    phone.start_native(&web).unwrap();
    assert!(phone.values() == before);
    assert_eq!(
        phone
            .store()
            .take_over(Some(&web.copy()), TakeOverChoice::Fresh),
        Err(StoreError::NotOwner)
    );
}

#[test]
fn changes_1_4_0_made_after_the_bridge_are_taken() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    let (id, edit) = web.mark.unwrap();
    phone.store().settle_web(true, id, edit).unwrap();
    assert!(!phone.file(PENDING_FILE).exists());
    web.change(&[(DRAFT, Some("1.4.0 again"))]);
    phone.start_native(&web).unwrap();
    assert_eq!(phone.values()[DRAFT], "1.4.0 again");
}

#[test]
fn a_page_that_was_emptied_or_went_back_is_restored() {
    for emptied in [true, false] {
        let phone = Phone::new();
        let mut web = used_app();
        web.start(&phone.store()).unwrap();
        let earlier = web.clone();
        web.edit(&[(DRAFT, Some("newest"))]);
        web.export(&phone.store()).unwrap();
        let mut page = if emptied { WebApp::default() } else { earlier };
        let mut taken = page.clone();
        page.start(&phone.store()).unwrap();
        assert_eq!(page.storage[DRAFT], "newest");
        assert_same(&phone, &page);

        // The new app takes the store too, whole.
        taken.unread = Databases::default();
        phone.start_native(&taken).unwrap();
        assert!(phone.values() == page.exported());
    }
}

#[test]
fn a_page_that_lost_the_hand_over_is_restored() {
    let (phone, before) = native_phone();
    phone.native(&[(DRAFT, Some("new app"))]);
    let mut web = before.clone();
    web.start(&phone.store()).unwrap();
    // WebKit had not written any of it.
    let mut web = before;
    web.start(&phone.store()).unwrap();
    assert_eq!(web.storage[DRAFT], "new app");
}

#[test]
fn the_page_cannot_write_what_it_does_not_own() {
    let (phone, mut web) = native_phone();
    let values = phone.values();
    web.edit(&[(DRAFT, Some("stale")), (TOKEN_KEY, None)]);
    assert_eq!(web.export(&phone.store()), Err(StoreError::NotOwner));
    web.mark = None;
    assert!(web.export(&phone.store()).is_err());
    assert!(phone.values() == values);

    web.start(&phone.store()).unwrap();
    assert_eq!(
        phone.store().record(owned(&[(DRAFT, Some("x"))])),
        Err(StoreError::NotOwner)
    );
}

#[test]
fn a_copy_older_than_the_store_is_refused() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    let earlier = web.clone();
    web.edit(&[(DRAFT, Some("newer"))]);
    web.export(&phone.store()).unwrap();
    let store = phone.store();
    assert_eq!(
        store.export_web(earlier.copy(), false),
        Err(StoreError::NotOwner)
    );
    assert_same(&phone, &web);
}

#[test]
fn a_session_that_is_gone_from_the_page_has_ended() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    // The app was killed before it could say so itself.
    web.edit(&session("token-2", &identity("token-2")));
    web.export(&phone.store()).unwrap();
    assert!(phone.store().web_state(Some("token-1")).unwrap().ended);
    assert!(!phone.store().web_state(Some("token-2")).unwrap().ended);
}

#[test]
fn what_the_page_had_is_kept_until_a_hand_over_ends() {
    let (phone, mut web) = native_phone();
    let older = |page: &WebApp| phone.store().older_data(page.exported()).unwrap();
    let had = older(&web);
    phone.store().begin_web(web.copy()).unwrap();
    let kept = std::fs::read(phone.file(BEFORE_FILE)).unwrap();
    // Killed while it wrote, the page starts again with half of its data.
    let half = WebApp::default();
    phone.store().begin_web(half.copy()).unwrap();
    assert!(older(&half) == had);

    web.start(&phone.store()).unwrap();
    assert!(!phone.file(BEFORE_FILE).exists());

    // One that an earlier hand over left behind says nothing about this one.
    web.edit(&[(DRAFT, Some("later"))]);
    web.export(&phone.store()).unwrap();
    phone.start_native(&web).unwrap();
    std::fs::write(phone.file(BEFORE_FILE), kept).unwrap();
    phone.store().begin_web(web.copy()).unwrap();
    assert_eq!(older(&half)[DRAFT], "later");
}

#[test]
fn an_ended_session_is_in_no_copy() {
    let (phone, mut web) = native_phone();
    phone.native(&[(TOKEN_KEY, None)]);
    assert!(!phone.values().contains_key(IDENTITY) && !phone.values().contains_key(LAST_TARGET));
    assert!(phone.values().contains_key(DRAFT));
    let stale = web.clone();
    web.start(&phone.store()).unwrap();
    assert!(!web.storage.contains_key(TOKEN_KEY));

    // Not from older data, nor after the store was lost, nor by 1.4.0.
    std::fs::remove_file(phone.file(STORE_FILE)).unwrap();
    let mut old = WebApp {
        mark: None,
        ..stale
    };
    phone.start_native(&old).unwrap();
    assert!(!phone.values().contains_key(TOKEN_KEY));
    std::fs::write(phone.file(STORE_FILE), b"damaged").unwrap();
    old.start_older(&phone.store()).unwrap();
    assert!(!old.storage.contains_key(TOKEN_KEY));

    old.edit(&session("token-2", &identity("token-2")));
    old.export(&phone.store()).unwrap();
    phone.start_native(&old).unwrap();
    assert_eq!(phone.values()[TOKEN_KEY], "token-2");
}

/// The page writes the ended token down before its copy, without needing the key.
#[test]
fn a_sign_out_counts_when_only_its_list_was_written() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    let not_flushed = web.clone();
    phone.fail_keystore(Some(KeystoreError::Unavailable("locked".into())));
    phone.store().end_session("token-1").unwrap();
    phone.fail_keystore(None);
    let mut web = not_flushed;
    web.start(&phone.store()).unwrap();
    assert!(!web.storage.contains_key(TOKEN_KEY));
    assert!(!phone.values().contains_key(TOKEN_KEY));
}

#[test]
fn an_unread_database_keeps_its_copy_or_is_asked_about() {
    let account = Databases::named(&["idb:ferryx.account/".to_string()]);
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    let key = web.storage[ATTACH_KEY].clone();
    web.unread = account;
    web.edit(&[(DRAFT, Some("newer"))]);
    web.export(&phone.store()).unwrap();
    assert_eq!(phone.values()[ATTACH_KEY], key);
    phone.start_native(&web).unwrap();
    assert_eq!(phone.values()[ATTACH_KEY], key);
    assert_eq!(phone.values()[DRAFT], "newer");

    let phone = Phone::new();
    let mut web = used_app();
    web.unread = account;
    web.start(&phone.store()).unwrap();
    for bridged in [true, false] {
        if !bridged {
            std::fs::remove_file(phone.file(STORE_FILE)).unwrap();
        }
        let store = phone.store();
        let plan = store.plan_take_over(Some(&web.copy())).unwrap();
        assert_eq!(plan.missing, account.names());
    }
    assert_eq!(phone.start_native(&web), Err(StoreError::Incomplete));
    let store = phone.store();
    let blob = &web.blobs[BACKGROUND];
    store
        .stage_blob(BACKGROUND.into(), blob.0.clone(), &blob.1)
        .unwrap();
    store
        .take_over(Some(&web.copy()), TakeOverChoice::WithoutMissing)
        .unwrap();
    assert_same(&phone, &web);
}

#[test]
fn what_only_the_new_app_knows_is_not_handed_to_the_page() {
    let (phone, web) = native_phone();
    let store = phone.store();
    let pending = "ferryx.native.pendingSignIn";
    store
        .record(owned(&[(pending, Some("a credential"))]))
        .unwrap();
    assert!(phone.values().contains_key(pending));
    let entries = store.begin_web(web.copy()).unwrap().entries;
    assert!(!entries.contains_key(pending));
    assert!(entries.contains_key(ATTACH_KEY));
}

#[test]
fn a_database_the_page_could_not_take_back_is_not_exported() {
    let account = Databases::named(&["idb:ferryx.account/".to_string()]);
    let (phone, mut web) = native_phone();
    let store = phone.store();
    let key = phone.values()[ATTACH_KEY].clone();
    let handover = store.begin_web(web.copy()).unwrap();
    web.mark = Some((handover.id, handover.edit));
    web.change(&[(ATTACH_KEY, Some("a key the page made itself"))]);
    store.commit_web(handover.id, account).unwrap();
    assert_eq!(
        store.web_state(None).unwrap().restore_pending,
        account.names()
    );

    web.edit(&[(DRAFT, Some("goes on"))]);
    web.export(&store).unwrap();
    assert_eq!(phone.values()[ATTACH_KEY], key);
    assert_eq!(phone.values()[DRAFT], "goes on");
    assert_eq!(
        store.restore_entries().unwrap(),
        BTreeMap::from([(ATTACH_KEY.to_string(), key.clone())])
    );
    web.change(&[(ATTACH_KEY, Some(&key))]);
    store.restored(account).unwrap();
    assert!(store.web_state(None).unwrap().restore_pending.is_empty());
}

#[test]
fn the_user_decides_when_the_old_storage_cannot_be_read() {
    // Everything was copied: nothing to ask.
    let phone = Phone::new();
    let mut web = used_app();
    web.change(&[(
        QUEUE,
        Some(r#"{"version":1,"messages":[{"id":"1","text":"waiting"}]}"#),
    )]);
    web.start(&phone.store()).unwrap();
    let (id, edit) = web.mark.unwrap();
    phone.store().settle_web(true, id, edit).unwrap();
    phone
        .store()
        .take_over(None, TakeOverChoice::Nothing)
        .unwrap();
    assert_same(&phone, &web);

    for choice in [TakeOverChoice::Copy, TakeOverChoice::Fresh] {
        let phone = Phone::new();
        web.mark = None;
        web.start(&phone.store()).unwrap();
        let store = phone.store();
        assert!(store.open_native().unwrap().copy_saved_at.is_some());
        assert!(store.plan_take_over(None).unwrap().may_be_old);
        assert_eq!(
            store.take_over(None, TakeOverChoice::Nothing),
            Err(StoreError::Incomplete)
        );
        assert_eq!(owner(&phone), "web");
        store.take_over(None, choice).unwrap();
        assert!(phone.store().open_native().unwrap().ready);
        let values = phone.values();
        if choice == TakeOverChoice::Fresh {
            assert!(values.is_empty() && phone.file(REPLACED_FILE).exists());
        } else {
            // It may have been sent since.
            assert!(!values.contains_key(QUEUE));
            assert_eq!(values["ferryx.referenceChat.draft:h1|s1"], "waiting");
            assert_eq!(values[TOKEN_KEY], "token-1");
        }
    }
    let empty = Phone::new();
    assert_eq!(
        empty.store().plan_take_over(None),
        Err(StoreError::Incomplete)
    );
    empty
        .store()
        .take_over(None, TakeOverChoice::Fresh)
        .unwrap();
    assert!(empty.store().open_native().unwrap().ready);
}

#[test]
fn messages_of_older_data_are_never_sent_by_themselves() {
    let held = "ferryx.supervisorPane.outbox.default";
    let mut entries: BTreeMap<String, String> = owned(&[
        (
            QUEUE,
            Some(r#"{"version":1,"messages":[{"id":"1","text":"one"},{"id":"2","text":"two"}]}"#),
        ),
        ("ferryx.referenceChat.draft:h1|s1", Some("typed")),
        ("ferryx.referenceChat.followUp:h1|s2", Some("plain")),
        (
            held,
            Some(r#"[{"session":"s","text":"t"},{"session":"s","text":"u","reason":"failed"}]"#),
        ),
    ])
    .into_iter()
    .map(|(key, value)| (key, value.unwrap()))
    .collect();
    hold_messages(&mut entries);
    assert_eq!(
        entries["ferryx.referenceChat.draft:h1|s1"],
        "typed\n\none\n\ntwo"
    );
    assert_eq!(entries["ferryx.referenceChat.draft:h1|s2"], "plain");
    assert!(!entries.contains_key(QUEUE));
    let rows: Vec<serde_json::Value> = serde_json::from_str(&entries[held]).unwrap();
    assert!(rows[0]["reason"].is_string());
    assert_eq!(rows[1]["reason"], "failed");
}

/// Runs `work` on a copy of the phone once for each crash point it has.
fn at_every_crash_point<T: Clone>(
    prepare: impl Fn() -> (Phone, T),
    work: impl Fn(&Phone, &mut T) -> Result<(), StoreError>,
    after: impl Fn(&Phone, &mut T),
) {
    for point in 0.. {
        let (phone, mut state) = prepare();
        let crashed = crash::at(point, || work(&phone, &mut state));
        after(&phone, &mut state);
        if !crashed {
            assert!(point > 5, "there were no crash points");
            return;
        }
    }
}

#[test]
fn a_crash_anywhere_in_a_hand_over_loses_nothing() {
    at_every_crash_point(
        || {
            let (phone, web) = native_phone();
            phone.native(&[(DRAFT, Some("new app")), (QUEUE, Some("[]"))]);
            (phone, web)
        },
        |phone, web| web.start(&phone.store()),
        |phone, web| {
            let expected = phone.values();
            assert_eq!(expected[DRAFT], "new app");
            // Whichever app comes next has everything.
            let copy = web.clone();
            if owner(phone) == "native" {
                phone.start_native(&copy).unwrap();
                assert!(phone.values() == expected);
                // The page can still go back to what it had.
                let older = phone.store().older_data(web.exported()).unwrap();
                assert_eq!(older[DRAFT], used_app().storage[DRAFT]);
            }
            web.start(&phone.store()).unwrap();
            assert!(web.exported() == expected);
            assert_eq!(owner(phone), "web");
            web.start(&phone.store()).unwrap();
            assert!(!phone.file(BEFORE_FILE).exists());
        },
    );
}

#[test]
fn a_crash_anywhere_in_a_take_over_ends_in_one_take_over() {
    at_every_crash_point(
        || {
            let phone = Phone::new();
            let mut web = used_app();
            web.start(&phone.store()).unwrap();
            web.edit(&[(DRAFT, Some("newest"))]);
            (phone, web)
        },
        |phone, web| phone.start_native(web),
        |phone, web| {
            if owner(phone) == "web" {
                let mut bridge = web.clone();
                bridge.start(&phone.store()).unwrap();
                assert!(bridge.exported() == web.exported());
            }
            phone.start_native(web).unwrap();
            assert_same(phone, web);
            let report = phone.store().add_pins(&phone.attach_dir()).unwrap();
            assert_eq!((report.pins, report.pending), (1, false));
            assert_eq!(phone.store().add_pins(&phone.attach_dir()).unwrap().pins, 0);
        },
    );
}

#[test]
fn a_crash_while_the_page_key_is_adopted_never_keeps_a_token_of_the_former_key() {
    at_every_crash_point(
        || {
            let phone = Phone::new();
            let mut web = used_app();
            web.start(&phone.store()).unwrap();
            let former = phone.use_car();
            (phone, (web, former))
        },
        |phone, (web, _)| phone.start_native(web),
        |phone, (web, former)| {
            let page = parse_attach_key(&web.storage[ATTACH_KEY]).unwrap();
            if phone.core_key() == *former {
                assert_eq!(owner(phone), "web");
            } else {
                assert!(phone.core_key() == page && phone.car_tokens() == 0);
            }
            phone.start_native(web).unwrap();
            assert!(phone.core_key() == page);
            assert_eq!(phone.car_tokens(), 0);

            // A token of the new key stays, also through a rollback and the next take-over.
            phone.use_car();
            phone.start_native(web).unwrap();
            let page_key = web.storage[ATTACH_KEY].clone();
            web.start(&phone.store()).unwrap();
            assert_eq!(web.storage[ATTACH_KEY], page_key);
            phone.start_native(web).unwrap();
            assert!(phone.core_key() == page);
            assert_eq!(phone.car_tokens(), 1);
        },
    );
}

#[test]
fn a_take_over_waits_for_the_store_of_the_attach_key() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    // No file can be written below a file.
    std::fs::write(phone.attach_dir(), b"").unwrap();
    assert_eq!(phone.start_native(&web), Err(StoreError::KeyUnavailable));
    assert_eq!(owner(&phone), "web");
    std::fs::remove_file(phone.attach_dir()).unwrap();
    phone.start_native(&web).unwrap();
    assert_same(&phone, &web);
}

#[test]
fn the_former_key_stays_until_the_tokens_of_the_car_are_gone() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    let former = phone.use_car();
    let tokens = phone.dir.path().join("device-tokens.json");
    let aside = phone.dir.path().join("aside");
    // No file can take the place of a directory.
    std::fs::rename(&tokens, &aside).unwrap();
    std::fs::create_dir(&tokens).unwrap();
    assert_eq!(phone.start_native(&web), Err(StoreError::KeyUnavailable));
    assert!(phone.core_key() == former);
    assert_eq!(owner(&phone), "web");
    std::fs::remove_dir(&tokens).unwrap();
    std::fs::rename(&aside, &tokens).unwrap();
    phone.start_native(&web).unwrap();
    assert!(phone.core_key() != former);
    assert_eq!(phone.car_tokens(), 0);
}

#[test]
fn a_damaged_core_key_gives_way_to_the_page_key_and_a_locked_one_does_not() {
    for damaged in [&b""[..], b"{\"publicKey\":\"AA"] {
        let phone = Phone::new();
        let mut web = used_app();
        web.start(&phone.store()).unwrap();
        phone.use_car();
        phone.damage_core_key(damaged);
        phone.start_native(&web).unwrap();
        assert!(phone.core_key() == web.attach_key());
        assert_eq!(phone.car_tokens(), 0);
    }

    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    let former = phone.use_car();
    let unlock = phone.lock_core_key();
    assert_eq!(phone.start_native(&web), Err(StoreError::KeyUnavailable));
    assert_eq!((owner(&phone), phone.car_tokens()), ("web", 1));
    unlock();
    assert!(phone.core_key() == former);
    phone.start_native(&web).unwrap();
    assert!(phone.core_key() == web.attach_key());
}

#[test]
fn a_core_key_damaged_after_the_take_over_is_restored_at_the_next_start() {
    let (phone, web) = native_phone();
    assert!(phone.core_key() == web.attach_key());
    phone.use_car();

    // A locked one is left alone, and holds nothing up.
    let unlock = phone.lock_core_key();
    assert!(phone.store().open_native().unwrap().ready);
    unlock();
    assert!(phone.core_key() == web.attach_key());
    assert_eq!(phone.car_tokens(), 1);

    phone.damage_core_key(b"damaged");
    assert!(phone.store().open_native().unwrap().ready);
    assert!(phone.core_key() == web.attach_key());
    assert_eq!(phone.car_tokens(), 0);
}

#[test]
fn without_a_stored_key_a_damaged_core_key_is_replaced_by_a_new_one() {
    let phone = Phone::new();
    let store = phone.store();
    store.take_over(None, TakeOverChoice::Fresh).unwrap();
    let former = phone.use_car();
    store.open_native().unwrap();
    assert!(phone.core_key() == former);

    phone.damage_core_key(b"damaged");
    store.open_native().unwrap();
    let new = phone.core_key();
    assert!(new != former);
    assert_eq!(phone.car_tokens(), 0);
    store.open_native().unwrap();
    assert!(phone.core_key() == new);

    // The phone lost all its keys: the store starts empty, and the app can still connect.
    phone.use_car();
    phone.damage_core_key(b"damaged");
    phone.keystore.lock().unwrap().secrets.clear();
    let opened = phone.store().open_native().unwrap();
    assert!(opened.ready && opened.unreadable);
    assert!(phone.core_key() != new);
}

#[test]
fn without_a_usable_page_key_the_core_keeps_its_own() {
    let (_, one) = attach_key();
    let broken = one.replace("\"privateKey\":\"", "\"privateKey\":\"AAAA");
    for key in [None, Some(broken.as_str())] {
        let phone = Phone::new();
        let former = phone.use_car();
        let mut web = used_app();
        web.change(&[(ATTACH_KEY, key)]);
        phone.start_native(&web).unwrap();
        assert!(phone.core_key() == former);
        assert_eq!(phone.car_tokens(), 1);
    }
    let phone = Phone::new();
    let former = phone.use_car();
    let store = phone.store();
    store.take_over(None, TakeOverChoice::Fresh).unwrap();
    assert!(phone.core_key() == former);
}

#[test]
fn a_crash_anywhere_in_an_export_loses_nothing() {
    at_every_crash_point(
        || {
            let phone = Phone::new();
            let mut web = used_app();
            web.start(&phone.store()).unwrap();
            web.edit(&[(DRAFT, Some("newest"))]);
            web.blobs
                .insert(BACKGROUND.into(), ("new".into(), b"new".to_vec()));
            (phone, web)
        },
        |phone, web| web.export(&phone.store()),
        |phone, web| {
            let expected = web.exported();
            web.start(&phone.store()).unwrap();
            assert!(web.exported() == expected);
            assert_same(phone, web);
        },
    );
}

#[test]
fn a_crash_anywhere_in_a_sign_out_leaves_one_whole_session_or_none() {
    at_every_crash_point(
        native_phone,
        |phone, _| phone.store().record(owned(&[(TOKEN_KEY, None)])),
        |phone, web| {
            let signed_in = phone.values().contains_key(TOKEN_KEY);
            assert_eq!(phone.values().contains_key(IDENTITY), signed_in);
            web.start(&phone.store()).unwrap();
            assert_eq!(web.storage.contains_key(TOKEN_KEY), signed_in);
        },
    );
}

#[test]
fn a_crash_anywhere_in_a_choice_asks_again_or_is_final() {
    at_every_crash_point(
        || {
            let (phone, web) = native_phone();
            phone.native(&[(DRAFT, Some("new app"))]);
            (phone, web)
        },
        |phone, web| web.start_older(&phone.store()),
        |phone, web| {
            if owner(phone) == "native" {
                assert_eq!(phone.values()[DRAFT], "new app");
                web.start(&phone.store()).unwrap();
                assert_eq!(web.storage[DRAFT], "new app");
            } else {
                let older = used_app().storage[DRAFT].clone();
                web.start(&phone.store()).unwrap();
                assert_eq!(web.storage[DRAFT], older);
                assert!(phone.file(REPLACED_FILE).exists());
            }
        },
    );
}

#[test]
fn a_damaged_store_never_stops_an_app() {
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    let whole = std::fs::read(phone.file(STORE_FILE)).unwrap();
    let mut flipped = whole.clone();
    *flipped.last_mut().unwrap() ^= 1;
    let cut = whole[..whole.len() / 2].to_vec();
    for bytes in [flipped, cut] {
        std::fs::write(phone.file(STORE_FILE), &bytes).unwrap();
        // The page is the truth, for both apps.
        assert_eq!(phone.store().open_native().unwrap().copy_saved_at, None);
        web.start(&phone.store()).unwrap();
        assert_same(&phone, &web);
        assert_eq!(std::fs::read(phone.file(UNREADABLE_FILE)).unwrap(), bytes);
    }

    phone.start_native(&web).unwrap();
    let whole = std::fs::read(phone.file(STORE_FILE)).unwrap();
    for (position, unknown) in [(0, true), (8, true), (whole.len() - 1, false), (20, false)] {
        let mut bytes = whole.clone();
        bytes[position] ^= 0x40;
        std::fs::write(phone.file(STORE_FILE), &bytes).unwrap();
        assert_eq!(owner(&phone), if unknown { "unknown" } else { "native" });
        let mut page = web.clone();
        assert_eq!(page.start(&phone.store()), Err(StoreError::Unreadable));
        assert!(page.exported() == web.exported());
        let store = phone.store();
        let opened = store.open_native().unwrap();
        assert!(opened.ready != unknown && opened.unreadable);
        if unknown {
            // The page may be older than the lost data, so nothing is taken without a question.
            let page = web.copy();
            for key in store.plan_take_over(Some(&page)).unwrap().wanted_blobs {
                let (value, bytes) = &web.blobs[&key];
                store.stage_blob(key, value.clone(), bytes).unwrap();
            }
            assert!(store.plan_take_over(Some(&page)).unwrap().may_be_old);
            for page in [None, Some(&page)] {
                let taken = store.take_over(page, TakeOverChoice::Nothing);
                assert_eq!(taken, Err(StoreError::Incomplete));
                assert_eq!(std::fs::read(phone.file(STORE_FILE)).unwrap(), bytes);
            }
            store
                .take_over(Some(&page), TakeOverChoice::WithoutMissing)
                .unwrap();
            let mut older = web.exported();
            hold_messages(&mut older);
            assert!(phone.values() == older);
        } else {
            assert!(phone.values().is_empty());
        }
        assert_eq!(std::fs::read(phone.file(UNREADABLE_FILE)).unwrap(), bytes);
    }
}

#[test]
fn a_store_of_a_newer_build_is_unchanged_until_the_user_chooses() {
    for native in [true, false] {
        let (phone, mut web) = native_phone();
        if !native {
            web.start(&phone.store()).unwrap();
        }
        let mut newer = std::fs::read(phone.file(STORE_FILE)).unwrap();
        newer[6..8].copy_from_slice(&(disk::FORMAT + 1).to_be_bytes());
        std::fs::write(phone.file(STORE_FILE), &newer).unwrap();
        if native {
            assert_eq!(phone.store().open_native(), Err(StoreError::NewerFormat));
            assert_eq!(web.start(&phone.store()), Err(StoreError::NewerFormat));
            assert_eq!(std::fs::read(phone.file(STORE_FILE)).unwrap(), newer);
            web.start_older(&phone.store()).unwrap();
            assert_eq!(std::fs::read(phone.file(REPLACED_FILE)).unwrap(), newer);

            // The new app has no older data: it starts empty, beside the newer file.
            std::fs::write(phone.file(STORE_FILE), &newer).unwrap();
            std::fs::remove_file(phone.file(REPLACED_FILE)).unwrap();
            let store = phone.store();
            store.take_over(None, TakeOverChoice::Fresh).unwrap();
            assert_eq!(std::fs::read(phone.file(REPLACED_FILE)).unwrap(), newer);
            assert!(phone.values().is_empty());
            // What this version can read is never given up for an empty store.
            assert_eq!(
                store.take_over(None, TakeOverChoice::Fresh),
                Err(StoreError::NotOwner)
            );
            web.start(&phone.store()).unwrap();
        } else {
            // Emptied, the page is not the owner's data any more, and only the newer build can read it.
            let emptied = phone
                .store()
                .plan_take_over(Some(&WebApp::default().copy()));
            assert_eq!(emptied, Err(StoreError::NewerFormat));
            assert_eq!(std::fs::read(phone.file(STORE_FILE)).unwrap(), newer);
            web.start(&phone.store()).unwrap();
            assert_eq!(std::fs::read(phone.file(UNREADABLE_FILE)).unwrap(), newer);
        }
        assert_same(&phone, &web);
    }
}

#[test]
fn the_new_app_takes_the_page_over_a_newer_builds_copy() {
    for pending in [false, true] {
        let (phone, mut web) = native_phone();
        web.start(&phone.store()).unwrap();
        web.edit(&[(DRAFT, Some("only in the page"))]);
        let mut newer = std::fs::read(phone.file(STORE_FILE)).unwrap();
        newer[6..8].copy_from_slice(&(disk::FORMAT + 1).to_be_bytes());
        // The last byte of the head: the databases that only the store has.
        newer[8 + 25] = u8::from(pending);
        std::fs::write(phone.file(STORE_FILE), &newer).unwrap();
        if pending {
            assert_eq!(web.export(&phone.store()), Err(StoreError::NewerFormat));
            let store = phone.store();
            assert!(!store.open_native().unwrap().ready);
            let plan = store.plan_take_over(Some(&web.copy())).unwrap();
            assert_eq!(plan.missing, Databases(1).names());
            let taken = store.take_over(Some(&web.copy()), TakeOverChoice::Nothing);
            assert_eq!(taken, Err(StoreError::Incomplete));
            assert_eq!(std::fs::read(phone.file(STORE_FILE)).unwrap(), newer);
        } else {
            phone.start_native(&web).unwrap();
            assert_same(&phone, &web);
            assert_eq!(std::fs::read(phone.file(UNREADABLE_FILE)).unwrap(), newer);
        }
    }
}

#[test]
fn the_shell_knows_the_owner_without_a_lock_or_a_key() {
    let phone = Phone::new();
    let shell = || WebState::before_page(&phone);
    assert_eq!(shell().owner, "none");
    assert!(phone.file(PENDING_FILE).exists());

    let mut web = used_app();
    let store = phone.store();
    web.start(&store).unwrap();
    phone.fail_keystore(Some(KeystoreError::Unavailable("locked".into())));
    {
        // Another call stands still with the lock.
        let _held = store.lock().unwrap();
        assert_eq!(shell().owner, "web");
        assert!(web.clone().start_unanswered(&shell()));
    }
    phone.fail_keystore(None);

    // What an earlier process was told does not count: each start reads it again.
    let earlier = shell();
    phone.start_native(&web).unwrap();
    assert!(web.clone().start_unanswered(&earlier));
    assert_eq!(shell().owner, "native");
    assert!(!web.clone().start_unanswered(&shell()));
    web.start(&phone.store()).unwrap();
    assert!(
        !WebApp::default().start_unanswered(&shell()),
        "an emptied page"
    );

    std::fs::write(phone.file(STORE_FILE), b"damaged").unwrap();
    assert_eq!(shell().owner, "unknown");
    std::fs::remove_file(phone.file(STORE_FILE)).unwrap();
    std::fs::create_dir(phone.file(STORE_FILE)).unwrap();
    assert_eq!(
        shell().owner,
        "unknown",
        "unreadable is not the same as absent"
    );

    let other = Phone::new();
    other.keystore.lock().unwrap().no_directory = true;
    assert_eq!(WebState::before_page(&other).owner, "unknown");
    // The page always gets its list of keys, also where the store cannot be reached at all.
    let script = api::page_script();
    assert!(script.contains("\"rules\":[{") && script.contains("\"owner\":\"unknown\""));
}

#[test]
fn a_locked_phone_changes_nothing() {
    let locked = || Some(KeystoreError::Unavailable("locked".into()));
    let phone = Phone::new();
    let mut web = used_app();
    web.start(&phone.store()).unwrap();
    let whole = std::fs::read(phone.file(STORE_FILE)).unwrap();
    phone.fail_keystore(locked());
    // The bridge is the owner and goes on; its copy waits.
    web.edit(&[(DRAFT, Some("while locked"))]);
    web.start(&phone.store()).unwrap();
    assert_eq!(phone.store().open_native(), Err(StoreError::KeyUnavailable));
    assert_eq!(std::fs::read(phone.file(STORE_FILE)).unwrap(), whole);
    phone.fail_keystore(None);
    phone.start_native(&web).unwrap();
    assert_eq!(phone.values()[DRAFT], "while locked");

    phone.fail_keystore(locked());
    let before = web.exported();
    assert_eq!(web.start(&phone.store()), Err(StoreError::KeyUnavailable));
    assert!(web.exported() == before);
    phone.fail_keystore(None);

    // A key that is gone for good is another matter.
    phone.fail_keystore(Some(KeystoreError::Malformed));
    let opened = phone.store().open_native().unwrap();
    assert!(opened.ready && opened.unreadable);
}

#[test]
fn fields_of_a_newer_build_are_kept() {
    let (phone, _) = native_phone();
    let key = Zeroizing::new([7u8; 32]);
    MailPlatform::store(&phone, KEY_NAME, &key).unwrap();
    let document = format!(
        r#"{{"later":{{"a":1}},"entries":{{"{DRAFT}":{{"value":"d","alsoLater":true}}}}}}"#
    );
    let sealed = disk::seal(&key, STORE_FILE, Some(&native_head(4)), document.as_bytes()).unwrap();
    std::fs::write(phone.file(STORE_FILE), sealed).unwrap();
    phone.native(&[(HOSTS, Some("e"))]);
    let sealed = std::fs::read(phone.file(STORE_FILE)).unwrap();
    let plaintext = disk::unseal(&key, STORE_FILE, true, &sealed).unwrap();
    let written: serde_json::Value = serde_json::from_slice(&plaintext).unwrap();
    assert_eq!(written["later"]["a"], 1);
    assert_eq!(written["entries"][DRAFT]["alsoLater"], true);
    assert_eq!(Head::read(&sealed).unwrap().edit, 6);
}

#[test]
fn only_listed_keys_are_kept_whoever_sends_them() {
    let phone = Phone::new();
    let mut web = used_app();
    web.storage
        .insert("ferryx.projects".into(), "desktop".into());
    let mut page = web.copy();
    page.entries
        .insert("ferryx.projects".into(), "desktop".into());
    page.id = Some(Uuid::new_v4());
    let (value, bytes) = &web.blobs[BACKGROUND];
    let store = phone.store();
    store
        .stage_blob(BACKGROUND.into(), value.clone(), bytes)
        .unwrap();
    store.export_web(page, false).unwrap();
    assert!(!phone.values().contains_key("ferryx.projects"));
    phone.start_native(&web).unwrap();
    phone.native(&[("ferryx.projects", Some("x"))]);
    assert!(!phone.values().contains_key("ferryx.projects"));
}

#[test]
fn the_new_app_keeps_no_more_than_the_page_can_take() {
    let (phone, _) = native_phone();
    let large = "가".repeat(PAGE_LIMIT / 2);
    assert_eq!(
        phone.store().record(owned(&[(DRAFT, Some(&large))])),
        Err(StoreError::Full)
    );
    assert_eq!(phone.values()[DRAFT], used_app().storage[DRAFT]);
    phone.native(&[(DRAFT, Some(&large[..large.len() / 2]))]);
    phone.native(&[(DRAFT, None)]);
}

#[test]
fn machine_keys_never_hold_up_a_take_over() {
    let (phone, _) = native_phone();
    let dir = phone.attach_dir();
    std::fs::create_dir_all(&dir).unwrap();
    attach_bridge::record_pin(&dir, "m9", "1", "key").unwrap();
    let file = dir.join("machine-attach-pins.json");
    let pins = std::fs::read(&file).unwrap();
    std::fs::write(&file, b"{damaged").unwrap();
    assert!(phone.store().add_pins(&dir).unwrap().pending);
    assert_eq!(std::fs::read(&file).unwrap(), b"{damaged");
    std::fs::write(&file, pins).unwrap();
    let report = phone.store().add_pins(&dir).unwrap();
    assert_eq!((report.pins, report.pending), (1, false));
    assert_eq!(
        check_pin(&dir, "m1", "3", "another-key"),
        Err(BridgeError::MachineKeyChanged)
    );
}

#[test]
fn a_pin_the_new_app_proved_itself_stays() {
    let (phone, _) = native_phone();
    let dir = phone.attach_dir();
    attach_bridge::record_pin(&dir, "m1", "4", "newer-key").unwrap();
    assert_eq!(phone.store().add_pins(&dir).unwrap().pins, 0);
    assert_eq!(
        check_pin(&dir, "m1", "4", "machine-key"),
        Err(BridgeError::MachineKeyChanged)
    );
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
    phone.start_native(&web).unwrap();
    assert_eq!(
        phone.store().attach_key_state(),
        Ok(AttachKeyState::Invalid)
    );
    assert_eq!(phone.store().attach_identity(), Ok(None));
}

#[test]
fn a_new_install_is_known_by_its_missing_web_storage() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("no_backup").join(DIRECTORY);
    assert!(old_web_storage(&store, None));
    assert!(!old_web_storage(&store, Some("app_webview")));
    std::fs::create_dir(root.path().join("app_webview")).unwrap();
    assert!(old_web_storage(&store, Some("app_webview")));
}

#[tokio::test]
async fn the_imported_key_opens_a_paired_machine_and_a_changed_host_key_is_refused() {
    let machine = generate_attach_identity();
    let (phone_key, value) = attach_key();
    let paired = phone_key.public_key.clone();
    let address = test_machine::spawn_bound(
        machine.clone(),
        "m1",
        "3",
        move |key| key == paired,
        |_| async {},
    )
    .await;
    let phone = Phone::new();
    let former = phone.use_car();
    let mut web = used_app();
    web.change(&[
        (ATTACH_KEY, Some(&value)),
        (PIN, Some(&pin("3", &machine.public_key))),
    ]);
    phone.start_native(&web).unwrap();
    phone.store().add_pins(&phone.attach_dir()).unwrap();

    let identity = phone.core_key();
    assert!(identity == phone_key);
    assert!(phone.store().attach_identity().unwrap() == Some(phone_key));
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

    assert_eq!(
        prove_direct_route(&dir, &former, &request(&machine.public_key)).await,
        Err(BridgeError::Unauthenticated)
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
    web.start(&phone.store()).unwrap();
    phone.start_native(&web).unwrap();
    phone.store().begin_web(web.copy()).unwrap();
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
        id: None,
        edit: 0,
        entries: vec![entry.clone()],
        unread: Vec::new(),
    };
    let handover = api::WebHandover {
        id: String::new(),
        edit: 0,
        entries: vec![entry.clone()],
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
        format!("{handover:?}"),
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
