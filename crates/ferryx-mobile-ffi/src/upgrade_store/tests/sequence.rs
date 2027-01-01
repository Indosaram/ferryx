//! Random use of one phone with 1.4.0, the bridge, the new app and the rollback build: failed syncs,
//! lost and emptied localStorage, crashes and sign-outs. The seeds are fixed.
//!
//! Two things have to hold at every start: a value the store has taken is there unless the user
//! changed it later in an app that had seen it, and a token that was signed out is in neither app.

use super::*;

const SEEDS: u64 = 600;
const STEPS: u32 = 60;
const CHECKED: [&str; 4] = [TOKEN_KEY, DRAFT, HOSTS, ATTACH_KEY];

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
    /// 1.4.0: no store, no marks.
    Old,
    /// The bridge or the rollback build, whose launch sync worked.
    Synced,
    /// The same after a failed sync: it only queues.
    Waiting,
    /// The same after a later merge while it runs.
    Merged,
    New,
}

/// The values a key may have at the next start, and who wrote the one in the store.
#[derive(Clone)]
struct Known {
    stored: Option<String>,
    native: bool,
    allowed: BTreeSet<Option<String>>,
}

struct Run {
    random: Random,
    phone: Phone,
    web: WebApp,
    /// What localStorage on disk was some writes ago. Not further back than the last time the store
    /// compared it: an older value that was never sent cannot be told from a new one.
    earlier: Vec<WebApp>,
    app: App,
    known: BTreeMap<&'static str, Known>,
    ended: BTreeSet<String>,
    count: u32,
    log: Vec<String>,
}

impl Run {
    fn new(seed: u64) -> Self {
        let nothing = Known {
            stored: None,
            native: false,
            allowed: BTreeSet::from([None]),
        };
        Self {
            random: Random(seed),
            phone: Phone::new(),
            web: WebApp::default(),
            earlier: Vec::new(),
            app: App::Old,
            known: CHECKED.map(|key| (key, nothing.clone())).into(),
            ended: BTreeSet::new(),
            count: 0,
            log: vec![format!("seed {seed}")],
        }
    }

    fn fail(&self, what: &str) -> ! {
        panic!("{what}\n{}", self.log.join("\n"))
    }

    fn check(&self, place: &str, values: &BTreeMap<String, String>) {
        for key in CHECKED {
            let value = values.get(key).cloned();
            if !self.known[key].allowed.contains(&value) {
                let allowed = &self.known[key].allowed;
                self.fail(&format!("{place}: {key} is {value:?}, not {allowed:?}"));
            }
        }
        if let Some(token) = values.get(TOKEN_KEY) {
            if self.ended.contains(token) {
                self.fail(&format!("{place}: {token} is back"));
            }
        }
    }

    /// The store has these values and no other app has newer ones.
    fn settle(&mut self, values: &BTreeMap<String, String>, native: bool) {
        for (key, known) in &mut self.known {
            let value = values.get(*key).cloned();
            if known.stored != value {
                known.native = native;
            }
            known.allowed = BTreeSet::from([value.clone()]);
            known.stored = value;
        }
    }

    /// A change only the page has. It counts when the page knew the stored value, or when no other
    /// app wrote that.
    fn page_has(&mut self, key: &'static str, before: Option<String>, value: Option<String>) {
        let signs_in = key == TOKEN_KEY && value.is_some() && self.app != App::Old;
        let known = self.known.get_mut(key).unwrap();
        let fresh_key = key == ATTACH_KEY && known.stored.is_some();
        if !fresh_key && (signs_in || !known.native || known.allowed.contains(&before)) {
            known.allowed.insert(value);
        }
    }

    fn start_page(&mut self) {
        let before = self.web.clone();
        let store = self.phone.store();
        // A sync marks the page's storage as possibly newer before anything can fail. A disk that
        // refuses even that is not part of this test.
        store.settle_web(false).unwrap();
        if self.random.one_in(4) {
            self.app = App::Waiting;
            return;
        }
        if self.random.one_in(6) {
            let point = self.random.below(12) as u32;
            let web = &mut self.web;
            if crash::at(point, || web.try_start(&store)) {
                // The page had not taken the answer yet.
                self.web = before;
                self.app = App::Waiting;
                self.log.push(format!("  crashed at {point}"));
                // The store may have taken the page's values already.
                let values = self.phone.values();
                for (key, known) in &mut self.known {
                    if known.stored.as_ref() != values.get(*key) {
                        known.stored = values.get(*key).cloned();
                        known.native = false;
                    }
                }
                return;
            }
        } else {
            self.web.start(&self.phone);
        }
        self.app = App::Synced;
        let values = self.phone.values();
        self.check("page", &self.web.storage.clone());
        self.check("store", &values);
        self.settle(&values, false);
    }

    fn start_new(&mut self) {
        self.app = App::New;
        let store = self.phone.store();
        let needed = store.open_native().unwrap().needs_web_export;
        let unread = needed && self.random.one_in(3);
        if needed && !unread {
            store
                .sync_web(self.web.exported(), &self.web.page())
                .unwrap();
        }
        store
            .finish_import(&self.phone.attach_dir(), unread)
            .unwrap();
        self.log.push(format!("  needed {needed}, unread {unread}"));
        let values = self.phone.values();
        if unread {
            // Also once it gives up: the page keeps its changes, and brings them if it runs again.
            return;
        }
        self.check("new app", &values);
        if needed {
            self.settle(&values, false);
        }
        // Else 1.4.0 can have run after the bridge had settled. The page has its changes still, and
        // brings them at its next sync.
    }

    fn start(&mut self) {
        self.earlier.clear();
        let next = self.random.below(4);
        self.log.push(format!("start {next}"));
        match next {
            // 1.4.0 leaves the page's session mark as it is, so its own sign-in would get that date.
            // It can only be put over a bridge by hand.
            0 if self.web.session.is_none() => self.app = App::Old,
            0..=2 => self.start_page(),
            _ => self.start_new(),
        }
    }

    fn lose_storage(&mut self) {
        if self.random.one_in(2) || self.earlier.is_empty() {
            self.log.push("storage emptied".to_string());
            self.web = WebApp::default();
        } else {
            let index = self.random.below(self.earlier.len() as u64) as usize;
            self.log.push("storage lost its last writes".to_string());
            self.web = self.earlier[index].clone();
        }
        self.start();
    }

    fn next_value(&mut self) -> (&'static str, Option<String>) {
        self.count += 1;
        let count = self.count;
        match self.random.below(8) {
            0 => (TOKEN_KEY, Some(format!("token-{count}"))),
            1 => (TOKEN_KEY, None),
            2 => (DRAFT, None),
            3 | 4 => (HOSTS, Some(format!("hosts {count}"))),
            _ => (DRAFT, Some(format!("text {count}"))),
        }
    }

    fn change_in_new(&mut self, key: &'static str, value: Option<String>) {
        let values = self.phone.values();
        if values.get(key) == value.as_ref() {
            // Removing what the new app never had removes nothing from a page it could not read.
            return;
        }
        let ended = values.get(TOKEN_KEY).cloned();
        let identity = identity(value.as_deref().unwrap_or_default());
        let changes = match (key, value.as_deref()) {
            (TOKEN_KEY, Some(token)) => owned(&session(token, &identity)),
            (key, value) => owned(&[(key, value)]),
        };
        let store = self.phone.store();
        let point = self.random.below(40) as u32;
        let crashed = crash::at(point, || store.record(Writer::Native, changes).map(drop));
        let known = self.known.get_mut(key).unwrap();
        known.allowed.insert(value.clone());
        if crashed {
            self.log.push("  crashed".to_string());
            self.start_new();
            return;
        }
        known.stored = value.clone();
        known.native = true;
        known.allowed = BTreeSet::from([value.clone()]);
        if key == TOKEN_KEY && value.is_none() {
            self.ended.extend(ended);
        }
    }

    fn change_in_page(&mut self, key: &'static str, value: Option<String>) {
        let before = self.web.storage.get(key).cloned();
        if before == value {
            return;
        }
        self.earlier.push(self.web.clone());
        if self.earlier.len() > 5 {
            self.earlier.remove(0);
        }
        let identity = identity(value.as_deref().unwrap_or_default());
        let changes = match (key, value.as_deref()) {
            (TOKEN_KEY, Some(token)) => session(token, &identity).to_vec(),
            (TOKEN_KEY, None) => vec![(TOKEN_KEY, None), (ORIGIN_KEY, None), (IDENTITY, None)],
            (key, value) => vec![(key, value)],
        };
        let mut sent = sent(&changes);
        for change in &mut sent {
            change.base = self.web.storage.get(&change.key).cloned();
        }
        self.web.change(&changes);
        self.page_has(key, before.clone(), value.clone());
        if self.app == App::Old {
            return;
        }
        if key == TOKEN_KEY {
            if self.web.session.is_none() {
                self.web.held = before.clone();
            }
            self.web.session = Some(match value {
                Some(_) => PageSession::SignedIn,
                None => PageSession::SignedOut,
            });
        }
        if self.app == App::Waiting || self.random.one_in(8) {
            // Not copied, and the process may end before it is.
            if self.app != App::Waiting {
                self.app = App::Waiting;
                self.start();
            }
            return;
        }
        let cursor = self
            .phone
            .store()
            .record_web(&self.web.page(), sent)
            .unwrap();
        if self.app == App::Synced {
            self.web.cursor = Some(cursor);
        }
        self.web.session = None;
        self.web.held = None;
        let values = self.phone.values();
        self.check("store after a change", &values);
        if self.app == App::Synced && values.get(key) != value.as_ref() {
            self.fail("a change of a synced page was refused");
        }
        self.settle(&values, false);
        if key == TOKEN_KEY && value.is_none() {
            self.ended.extend(before);
        }
    }

    /// A page whose launch sync failed gets through later.
    fn merge_late(&mut self) {
        self.earlier.clear();
        let held = self.web.held.clone();
        let signed_out = self.web.session == Some(PageSession::SignedOut);
        self.phone
            .store()
            .sync_web(self.web.exported(), &self.web.page())
            .unwrap();
        self.web.session = None;
        self.web.held = None;
        self.app = App::Merged;
        if signed_out {
            self.ended.extend(held);
        }
        let values = self.phone.values();
        self.check("store after a late merge", &values);
        self.settle(&values, false);
    }

    fn needs_attach_key(&mut self) {
        let (_, fresh) = attach_key();
        if self.app == App::New || self.web.storage.contains_key(ATTACH_KEY) {
            return;
        }
        self.change_in_page(ATTACH_KEY, Some(fresh));
    }

    fn step(&mut self) {
        match self.random.below(12) {
            0..=2 => self.start(),
            3 if self.random.one_in(3) => self.lose_storage(),
            4 | 5 if self.app == App::Waiting => {
                self.log.push("late merge".to_string());
                self.merge_late();
            }
            6 => {
                self.log.push("attach key".to_string());
                self.needs_attach_key();
            }
            7 if self.app == App::Synced => {
                self.log.push("goes to the background".to_string());
                self.phone.store().settle_web(true).unwrap();
            }
            _ => {
                if self.app == App::Synced && self.random.one_in(20) {
                    // More often than a record remembers.
                    for _ in 0..17 {
                        if self.app != App::Synced {
                            // The process ended on the way.
                            break;
                        }
                        self.count += 1;
                        self.change_in_page(HOSTS, Some(format!("hosts {}", self.count)));
                    }
                    self.log
                        .push(format!("many changes, to hosts {}", self.count));
                    return;
                }
                let (key, value) = self.next_value();
                self.log.push(format!("{:?}: {key} = {value:?}", self.app));
                if self.app == App::New {
                    self.change_in_new(key, value);
                } else {
                    if self.app == App::Synced {
                        self.phone.store().settle_web(false).unwrap();
                    }
                    self.change_in_page(key, value);
                }
            }
        }
    }
}

#[test]
fn random_use_loses_no_newer_value_and_brings_no_ended_session_back() {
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
