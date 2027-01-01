//! Random use of one phone with 1.4.0, the bridge, the new app and the rollback build, with fixed
//! seeds: crashes, lost and emptied page storage, a full one, a locked phone, a store that does not
//! answer, an old storage that cannot be read, use without an account, and the choices a user makes.
//!
//! There is one true state. Every owner has to start with exactly that, entry by entry. Only a logged
//! choice may drop something from it.

use super::*;

const SEEDS: u64 = 600;
const STEPS: u32 = 60;
const STASH: &str = "ferryx.chat.composerStash:v1";
/// Whose the unsent texts are, see `accountDrafts.ts`.
const TEXT_OWNER: &str = "ferryx.chatDrafts.account";
const LISTS: [&str; 3] = [HOSTS, QUEUE, STASH];
const TEXTS: [&str; 3] = [DRAFT, QUEUE, STASH];

/// SplitMix64.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (mixed ^ (mixed >> 31)) % limit
    }

    fn one_in(&mut self, limit: u64) -> bool {
        self.below(limit) == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum App {
    /// Nothing runs, or the notice is shown.
    Closed,
    Old,
    Bridge,
    New,
}

type Values = BTreeMap<String, String>;

struct Run {
    random: Random,
    phone: Phone,
    web: WebApp,
    /// What WebKit had on disk some changes ago.
    flushed: Vec<WebApp>,
    /// The store has all of the page.
    copied: bool,
    /// The page holds the true state, or can be restored to it.
    page_lost: bool,
    /// 1.4.0 ran after the page was settled, so nothing says that the copy is behind.
    unannounced: bool,
    app: App,
    truth: Values,
    ended: BTreeSet<String>,
    count: u32,
    log: Vec<String>,
}

fn rows(values: &Values, key: &str) -> Vec<String> {
    let list = values
        .get(key)
        .map(|value| serde_json::from_str(value).unwrap());
    list.unwrap_or_default()
}

impl Run {
    fn new(seed: u64) -> Self {
        let mut web = WebApp::default();
        web.change(&[("ferryx.remote.installation-id", Some("phone"))]);
        Self {
            random: Random(seed),
            phone: Phone::new(),
            truth: web.exported(),
            web,
            flushed: Vec::new(),
            copied: false,
            page_lost: false,
            unannounced: false,
            app: App::Old,
            ended: BTreeSet::new(),
            count: 0,
            log: vec![format!("seed {seed}")],
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        self.log.push(text.into());
    }

    fn fail(&self, what: &str) -> ! {
        panic!("{what}\n    {}", self.log.join("\n    "))
    }

    fn check(&self, place: &str, values: &Values) {
        for key in LISTS {
            let (have, want) = (rows(values, key), rows(&self.truth, key));
            for row in &want {
                if !have.contains(row) {
                    self.fail(&format!("{place}: {row} is missing from {key}"));
                }
            }
            for row in &have {
                if !want.contains(row) {
                    self.fail(&format!("{place}: {row} came back to {key}"));
                }
            }
        }
        let keys: BTreeSet<&String> = values.keys().chain(self.truth.keys()).collect();
        for key in keys {
            let (have, want) = (values.get(key), self.truth.get(key));
            if have != want {
                self.fail(&format!("{place}: {key} is {have:?}, not {want:?}"));
            }
        }
        if values
            .get(TOKEN_KEY)
            .is_some_and(|token| self.ended.contains(token))
        {
            self.fail(&format!("{place}: an ended session is back"));
        }
    }

    fn owner(&self) -> &'static str {
        owner(&self.phone)
    }

    fn lock(&mut self) -> bool {
        let locked = self.random.one_in(8);
        if locked {
            self.note("  locked");
            self.phone
                .fail_keystore(Some(KeystoreError::Unavailable("locked".into())));
        }
        locked
    }

    fn start_old(&mut self) {
        // Over the new app it shows its own older data: a known limit, as is an emptied storage.
        if self.owner() == "native" || self.page_lost {
            return;
        }
        self.note("1.4.0");
        self.app = App::Old;
        self.unannounced |= !self.phone.file(PENDING_FILE).exists();
    }

    fn start_bridge(&mut self) {
        self.note("bridge");
        self.app = App::Closed;
        let was_native = self.owner() == "native";
        let shell = WebState::before_page(self.phone.dir.path());
        if self.random.one_in(5) {
            self.note("  the store does not answer");
            if self.web.start_unanswered(&shell) {
                self.app = App::Bridge;
                self.copied = false;
                self.unannounced = false;
                self.check("page without an answer", &self.web.exported());
            }
            return;
        }
        let locked = self.lock();
        let store = self.phone.store();
        let point = if self.random.one_in(4) {
            self.random.below(60) as u32
        } else {
            u32::MAX
        };
        let web = &mut self.web;
        let mut outcome = Ok(());
        let crashed = crash::at(point, || {
            outcome = web.start(&store);
            match &outcome {
                Err(error @ StoreError::Storage { .. }) => Err(error.clone()),
                _ => Ok(()),
            }
        });
        self.phone.fail_keystore(None);
        if crashed {
            self.note(format!("  crashed at {point}"));
            self.copied = false;
            // The page may be half written now. Only the store decides until the next start.
            self.page_lost |= self.web.mark.is_none() && self.owner() != "none";
            return;
        }
        match outcome {
            Ok(()) => {}
            Err(StoreError::KeyUnavailable) if locked => {
                return self.note("  waits for the unlock")
            }
            Err(error) => self.fail(&format!("bridge: {error:?}")),
        }
        self.app = App::Bridge;
        self.copied = !locked;
        self.page_lost = false;
        self.unannounced = false;
        if was_native || self.random.one_in(3) {
            self.flushed.clear();
        }
        self.check("page", &self.web.exported());
        if self.copied {
            self.check("store", &self.phone.values());
        }
    }

    fn start_new(&mut self) {
        self.note("new app");
        self.app = App::Closed;
        let store = self.phone.store();
        if self.owner() != "native" {
            if self.lock() {
                let opened = store
                    .open_native()
                    .map(drop)
                    .and(store.take_over(None, TakeOverChoice::Nothing));
                self.phone.fail_keystore(None);
                if self.owner() == "native" || opened.is_ok() {
                    self.fail("a locked phone changed the owner");
                }
                return;
            }
            match self.random.below(6) {
                0 => {
                    if !self.take_copy() {
                        return;
                    }
                }
                1 => {
                    let point = self.random.below(40) as u32;
                    let (phone, web) = (self.phone.clone(), self.web.clone());
                    if crash::at(point, || phone.start_native(&web)) {
                        self.note(format!("  crashed at {point}"));
                    }
                    if self.owner() != "native" {
                        return;
                    }
                }
                _ => self.phone.start_native(&self.web).unwrap(),
            }
        }
        self.app = App::New;
        self.copied = false;
        self.check("new app", &self.phone.values());
    }

    /// The old storage cannot be read.
    fn take_copy(&mut self) -> bool {
        if self.unannounced || self.owner() == "none" {
            return false;
        }
        self.note("  old storage unreadable");
        let store = self.phone.store();
        match store.take_over(None, TakeOverChoice::Nothing) {
            Ok(()) => return true,
            Err(StoreError::Incomplete) => {}
            Err(error) => self.fail(&format!("take over: {error:?}")),
        }
        if self.random.one_in(2) {
            return false;
        }
        let mut copy = self.phone.values();
        hold_messages(&mut copy);
        self.note("  CHOICE: the last saved copy");
        store.take_over(None, TakeOverChoice::Copy).unwrap();
        self.truth = copy;
        true
    }

    /// The user goes on with the older data of the phone after a failed hand over.
    fn choose_older(&mut self) {
        if self.owner() != "native" || self.app != App::Closed {
            return;
        }
        if self.random.one_in(3) {
            // The choice cannot be noted, so there is none, and nothing changes.
            let before = self.phone.file(BEFORE_FILE);
            let kept = std::fs::read(&before).ok();
            disk::remove(&before).unwrap();
            std::fs::create_dir(&before).unwrap();
            let page = self.web.exported();
            let chosen = self.web.start_older(&self.phone.store());
            if chosen.is_ok() || self.web.exported() != page || self.owner() != "native" {
                self.fail("older data without the store");
            }
            std::fs::remove_dir(&before).unwrap();
            if let Some(kept) = kept {
                std::fs::write(&before, kept).unwrap();
            }
            return self.note("  the older data cannot be asked for");
        }
        let mut older = self.phone.store().older_data(self.web.exported()).unwrap();
        self.note("  CHOICE: the older data");
        older.retain(|key, _| {
            keys::scope(key) != Some(KeyScope::Blob) || self.web.blobs.contains_key(key)
        });
        self.web.start_older(&self.phone.store()).unwrap();
        self.truth = older;
        self.flushed.clear();
        self.page_lost = false;
        self.unannounced = false;
        self.copied = true;
        self.app = App::Bridge;
        self.check("older page", &self.web.exported());
        if !self.phone.file(PENDING_FILE).exists() {
            self.fail("nothing says that the page is in use again");
        }
    }

    fn lose_storage(&mut self) {
        // What was never copied is lost with the page, as in 1.4.0.
        if self.owner() == "none" || (self.owner() == "web" && !self.copied) {
            return;
        }
        self.app = App::Closed;
        self.page_lost = true;
        if self.flushed.is_empty() || self.random.one_in(2) {
            self.note("storage emptied");
            self.web = WebApp::default();
        } else {
            self.note("storage went back");
            let index = self.random.below(self.flushed.len() as u64) as usize;
            self.web = self.flushed[index].clone();
        }
    }

    /// The next change: one entry of a list, a draft, or the session.
    fn next_change(&mut self) -> Vec<(String, Option<String>)> {
        self.count += 1;
        let count = self.count;
        let choice = self.random.below(10);
        if choice < 5 {
            let key = LISTS[self.random.below(3) as usize];
            let mut list = rows(&self.truth, key);
            if !list.is_empty() && self.random.one_in(3) {
                list.remove(self.random.below(list.len() as u64) as usize);
            } else {
                list.push(format!("row {count}"));
            }
            return vec![(key.to_string(), Some(json(&list)))];
        }
        let token = format!("token-{count}");
        let identity = identity(&token);
        match choice {
            5 => {
                // Texts written without an account become the first one's.
                let account = ["account-1", "account-2"][self.random.below(2) as usize];
                let other = self
                    .truth
                    .get(TEXT_OWNER)
                    .is_some_and(|hash| hash != account);
                let mut changes = owned(&session(&token, &identity));
                if other {
                    changes.extend(owned(&TEXTS.map(|key| (key, None))));
                }
                changes.push((TEXT_OWNER.to_string(), Some(account.to_string())));
                changes
            }
            6 => {
                let mut changes = owned(&[
                    (TOKEN_KEY, None),
                    (ORIGIN_KEY, None),
                    (IDENTITY, None),
                    (LAST_TARGET, None),
                ]);
                // Signed out by the user, and not by the server.
                if self.random.one_in(2) {
                    changes.extend(owned(&TEXTS.map(|key| (key, None))));
                    changes.push((TEXT_OWNER.to_string(), None));
                }
                changes
            }
            7 => owned(&[(LAST_TARGET, Some("machine"))]),
            8 => owned(&[(DRAFT, None)]),
            _ => owned(&[(DRAFT, Some(&token))]),
        }
    }

    fn change(&mut self) {
        if self.app == App::Closed {
            return;
        }
        let changes = self.next_change();
        self.note(format!("  {:?}: {changes:?}", self.app));
        let token = self.truth.get(TOKEN_KEY).cloned();
        let mut truth = self.truth.clone();
        for (key, value) in &changes {
            match value {
                Some(value) => truth.insert(key.clone(), value.clone()),
                None => truth.remove(key),
            };
        }
        let replaced = token.filter(|token| truth.get(TOKEN_KEY) != Some(token));
        if self.app == App::New {
            let store = self.phone.store();
            let point = if self.random.one_in(5) {
                self.random.below(12) as u32
            } else {
                u32::MAX
            };
            if crash::at(point, || store.record(changes)) {
                self.note("  crashed");
                self.app = App::Closed;
                // One of both, whole. The user had no answer yet.
                if self.phone.values() != truth {
                    truth = self.truth.clone();
                    if self.phone.values() != truth {
                        // The ended session went first.
                        truth.retain(|key, _| {
                            !matches!(
                                keys::scope(key),
                                Some(KeyScope::Session | KeyScope::Account)
                            )
                        });
                    }
                }
            }
            self.truth = truth;
            if let Some(token) = replaced.filter(|token| self.truth.get(TOKEN_KEY) != Some(token)) {
                self.ended.insert(token);
            }
            self.check("new app after a change", &self.phone.values());
            return;
        }
        self.flushed.push(self.web.clone());
        if self.flushed.len() > 6 {
            self.flushed.remove(0);
        }
        let changes: Vec<(&str, Option<&str>)> = changes
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_deref()))
            .collect();
        let removes = changes.iter().all(|(_, value)| value.is_none());
        if self.app == App::Bridge && !removes && self.random.one_in(8) {
            // Only the mark, which has its room. The app tells the user.
            self.note("  the storage is full");
            self.web.edit(&[]);
            self.copied = false;
            return;
        }
        self.truth = truth;
        self.copied = false;
        if self.app == App::Old {
            self.web.change(&changes);
            return;
        }
        if removes && self.random.one_in(4) {
            // The process ends between the removal and its mark. Nobody heard of an ended session.
            self.note("  crashed before the mark");
            self.web.change(&changes);
            self.app = App::Closed;
            return;
        }
        self.web.edit(&changes);
        let store = self.phone.store();
        if let Some(token) = replaced {
            store.end_session(&token).unwrap();
            self.ended.insert(token);
        }
        // The copy fails now and then, or the process ends before it.
        if !self.lock() && !self.random.one_in(5) {
            self.web.export(&store).unwrap();
            self.copied = true;
            self.check("store after a change", &self.phone.values());
        }
        self.phone.fail_keystore(None);
    }

    fn settle(&mut self) {
        if self.app != App::Bridge {
            return;
        }
        let (id, edit) = self.web.mark.unwrap();
        self.phone.store().settle_web(true, id, edit).unwrap();
        if self.phone.file(PENDING_FILE).exists() == self.copied {
            self.fail("the marker is wrong");
        }
        self.app = App::Closed;
        self.note("to the background");
    }

    fn step(&mut self) {
        match self.random.below(16) {
            0 => self.start_old(),
            1 | 2 => self.start_bridge(),
            3 | 4 => self.start_new(),
            5 => self.lose_storage(),
            6 => self.settle(),
            7 if self.random.one_in(4) => self.choose_older(),
            _ => self.change(),
        }
    }
}

fn json(list: &[String]) -> String {
    serde_json::to_string(list).unwrap()
}

#[test]
fn random_use_loses_nothing_without_a_choice() {
    let next = std::sync::atomic::AtomicU64::new(0);
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if seed >= SEEDS {
                    return;
                }
                let mut run = Run::new(seed);
                for _ in 0..STEPS {
                    run.step();
                }
            });
        }
    });
}
