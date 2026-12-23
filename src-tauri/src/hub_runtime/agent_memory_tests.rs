use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferryx_hub::sync::AgentMemoryKey;
use tokio::sync::mpsc;

use super::*;

const PROJECT: &str = "ferryx-f3088a01";

fn bot(id: &str) -> SupervisorId {
    SupervisorId::parse(id).unwrap()
}

fn row(key: &str, content: &str, origin: &str, at: u32) -> AgentMemoryRow {
    AgentMemoryRow {
        id: AgentMemoryKey {
            identity_key: PROJECT.into(),
            kind: "file".into(),
            key: key.into(),
        },
        content: content.into(),
        content_sha256: ferryx_hub::usage::sha256_hex(content),
        parent_sha256: None,
        deleted: false,
        origin_machine: origin.into(),
        hlc: format!("{at:013}.000000.{origin}"),
        supersedes: Vec::new(),
        revision: 0,
    }
}

/// A harness whose memory is what the test puts in it. Every change gets a new version marker. It
/// applies rows as mhc does: a row replaces the text only when it names it as its parent.
struct FakePort {
    harness: &'static str,
    changes: Mutex<Vec<AgentMemoryRow>>,
    texts: Mutex<BTreeMap<String, String>>,
    /// Versions kept beside a text.
    beside: Mutex<Vec<String>>,
    /// Every version it exported or was given (content, tombstone), with its latest time.
    seen: Mutex<BTreeMap<(String, String, bool), String>>,
    /// Takes no row while set.
    refusing: AtomicBool,
    /// A call with more rows takes too long.
    most_rows: AtomicUsize,
    /// How many rows each call had.
    batches: Mutex<Vec<usize>>,
    left_out: AtomicUsize,
    unreadable: Mutex<BTreeMap<String, String>>,
    version: AtomicUsize,
    exports: AtomicUsize,
    applied: Mutex<Vec<String>>,
    broken: Mutex<Option<PortError>>,
    /// Ends the driver while it exports: the bot was switched.
    stop_in_export: Mutex<Option<watch::Sender<bool>>>,
}

impl FakePort {
    fn new(harness: &'static str) -> Arc<Self> {
        Arc::new(Self {
            harness,
            changes: Mutex::default(),
            texts: Mutex::default(),
            beside: Mutex::default(),
            seen: Mutex::default(),
            refusing: AtomicBool::new(false),
            most_rows: AtomicUsize::new(usize::MAX),
            batches: Mutex::default(),
            left_out: AtomicUsize::new(0),
            unreadable: Mutex::default(),
            version: AtomicUsize::new(0),
            exports: AtomicUsize::new(0),
            applied: Mutex::default(),
            broken: Mutex::default(),
            stop_in_export: Mutex::default(),
        })
    }

    /// Notes the version; returns whether it knew it.
    fn see(&self, row: &AgentMemoryRow) -> bool {
        let version = (row.id.key.clone(), row.content_sha256.clone(), row.deleted);
        let mut seen = self.seen.lock().unwrap();
        let at = seen.entry(version).or_default();
        let known = *at >= row.hlc;
        if !known {
            at.clone_from(&row.hlc);
        }
        known
    }

    fn change(&self, row: AgentMemoryRow) {
        self.see(&row);
        {
            let mut texts = self.texts.lock().unwrap();
            if row.deleted {
                texts.remove(&row.id.key);
            } else {
                texts.insert(row.id.key.clone(), row.content.clone());
            }
        }
        self.changes.lock().unwrap().push(row);
        self.version.fetch_add(1, Ordering::SeqCst);
    }

    fn break_with(&self, error: Option<PortError>) {
        *self.broken.lock().unwrap() = error;
    }

    fn text(&self, key: &str) -> Option<String> {
        self.texts.lock().unwrap().get(key).cloned()
    }

    fn beside(&self) -> Vec<String> {
        self.beside.lock().unwrap().clone()
    }

    fn applied(&self) -> Vec<String> {
        self.applied.lock().unwrap().clone()
    }

    fn exports(&self) -> usize {
        self.exports.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl AgentMemoryPort for FakePort {
    fn harness(&self) -> &'static str {
        self.harness
    }

    async fn status(&self) -> Result<(), PortError> {
        Ok(())
    }

    async fn identities(&self, _group: &SupervisorId) -> Result<PortIdentities, PortError> {
        match self.broken.lock().unwrap().clone() {
            Some(error) => Err(error),
            None => Ok(PortIdentities {
                identities: vec![PortIdentity {
                    key: PROJECT.into(),
                    version: Some(self.version.load(Ordering::SeqCst).to_string()),
                    watch: vec![PathBuf::from("heads")],
                }],
                unreadable: self.unreadable.lock().unwrap().clone(),
            }),
        }
    }

    async fn export(&self, _identity: &str, cursor: Option<&str>) -> Result<PortExport, PortError> {
        self.exports.fetch_add(1, Ordering::SeqCst);
        if let Some(stop) = self.stop_in_export.lock().unwrap().take() {
            stop.send(true).unwrap();
        }
        let since: usize = cursor.map_or(0, |cursor| cursor.parse().unwrap());
        let changes = self.changes.lock().unwrap();
        Ok(PortExport {
            export: AgentExport {
                cursor: changes.len().to_string(),
                rows: changes[since..].to_vec(),
                ..AgentExport::default()
            },
            left_out: self.left_out.load(Ordering::SeqCst),
        })
    }

    async fn apply(
        &self,
        _identity: &str,
        rows: &[AgentMemoryRow],
    ) -> Result<Vec<RowOutcome>, PortError> {
        self.batches.lock().unwrap().push(rows.len());
        if rows.len() > self.most_rows.load(Ordering::SeqCst) {
            return Err(PortError::new(TIMED_OUT, "too many rows"));
        }
        let sha = |text: String| ferryx_hub::usage::sha256_hex(&text);
        Ok(rows
            .iter()
            .map(|row| {
                if self.refusing.load(Ordering::SeqCst) {
                    return RowOutcome::Refused { permanent: false };
                }
                self.applied.lock().unwrap().push(row.content.clone());
                if !row.deleted {
                    self.beside.lock().unwrap().retain(|text| {
                        let kept = sha(text.clone());
                        !row.supersedes.iter().any(|old| old.content_sha256 == kept)
                    });
                }
                let held = self.text(&row.id.key).map(sha);
                // A version it knows is passed over, unless it replaces what is here.
                let follows = held.is_some() && held == row.parent_sha256;
                if self.see(row) && !follows {
                    let contains = if row.deleted {
                        held.is_none()
                    } else {
                        held.as_ref() == Some(&row.content_sha256)
                    };
                    return RowOutcome::Landed {
                        holds: held,
                        contains,
                    };
                }
                let contains = if row.deleted {
                    held.is_none() || held.as_ref() == Some(&row.content_sha256)
                } else {
                    held.is_none()
                        || held == row.parent_sha256
                        || held.as_ref() == Some(&row.content_sha256)
                };
                if contains {
                    // The worst harness for an echo: it exports what it was just given.
                    self.change(row.clone());
                } else if !row.deleted {
                    self.beside.lock().unwrap().push(row.content.clone());
                }
                RowOutcome::Landed {
                    holds: self.text(&row.id.key).map(sha),
                    contains,
                }
            })
            .collect())
    }
}

#[derive(Default)]
struct FakeWatch(Mutex<BTreeSet<PathBuf>>);

#[async_trait]
impl DirWatch for FakeWatch {
    async fn set(&self, dirs: BTreeSet<PathBuf>) {
        *self.0.lock().unwrap() = dirs;
    }
}

/// One machine: its data directory, its store of the group and the driver over its ports.
struct Machine {
    id: &'static str,
    store: MemoryStore,
    outgoing: Arc<Notify>,
    status: Arc<Mutex<SyncStatus>>,
    dirs: Arc<FakeWatch>,
    stop: watch::Sender<bool>,
    sync: AgentSync,
}

impl Machine {
    async fn new(
        id: &'static str,
        group: &str,
        data_dir: &Path,
        ports: Vec<Arc<dyn AgentMemoryPort>>,
    ) -> Self {
        let store = MemoryStore::open(&data_dir.join(format!("supervisor-memory-{group}.sqlite")))
            .await
            .unwrap();
        let outgoing = Arc::new(Notify::new());
        let status = Arc::new(Mutex::new(SyncStatus::default()));
        let dirs = Arc::new(FakeWatch::default());
        let (stop, stopped) = watch::channel(false);
        let shared = Shared {
            store: store.clone(),
            data_dir: data_dir.to_owned(),
            outgoing: Arc::clone(&outgoing),
            incoming: Arc::default(),
            status: Arc::clone(&status),
        };
        let watch = Arc::clone(&dirs) as Arc<dyn DirWatch>;
        let sync = AgentSync::new(bot(group), shared, ports, watch, stopped);
        Self {
            id,
            store,
            outgoing,
            status,
            dirs,
            stop,
            sync,
        }
    }

    fn harness(&self, harness: &str) -> HarnessStatus {
        let status = self.status.lock().unwrap();
        let found = status.harnesses.iter().find(|h| h.harness == harness);
        found.cloned().unwrap()
    }

    fn supported(&self) -> Vec<String> {
        supported(&self.status.lock().unwrap())
    }

    /// Whether the last round woke the exchange driver.
    async fn woke_exchange(&self) -> bool {
        tokio::select! {
            biased;
            () = self.outgoing.notified() => true,
            () = std::future::ready(()) => false,
        }
    }

    /// Exchange rounds with the group's holder until neither has more; returns the rows pushed.
    async fn exchange(&self, holder: &Machine) -> usize {
        let mut pushed = 0;
        for _ in 0..10 {
            let round = sync::prepare_exchange_for(
                &self.store,
                &self.sync.bot,
                self.id,
                holder.id,
                None,
                &self.supported(),
            )
            .await
            .unwrap();
            pushed += round
                .request
                .agent_memory
                .iter()
                .flat_map(|offer| &offer.harnesses)
                .map(|push| push.rows.len())
                .sum::<usize>();
            let answer = sync::apply_exchange_with(
                &holder.store,
                round.request.clone(),
                &holder.supported(),
            )
            .await
            .unwrap();
            if !sync::complete_exchange(&self.store, round, answer)
                .await
                .unwrap()
                .more
            {
                return pushed;
            }
        }
        panic!("the exchange did not settle");
    }
}

#[tokio::test]
async fn a_round_exports_local_changes_and_applies_a_peers_rows_once_without_an_echo() {
    let (dir_a, dir_h) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (port_a, port_h) = (FakePort::new("fake"), FakePort::new("fake"));
    let a = Machine::new("a", "work", dir_a.path(), vec![port_a.clone()]).await;
    let holder = Machine::new("h", "work", dir_h.path(), vec![port_h.clone()]).await;

    port_a.change(row("notes/x.md", "from a", "a", 1));
    a.sync.round().await;
    holder.sync.round().await;
    assert!(a.woke_exchange().await, "a stored row must reach the peers");
    assert_eq!(*a.dirs.0.lock().unwrap(), [PathBuf::from("heads")].into());
    assert_eq!(a.exchange(&holder).await, 1);

    holder.woke_exchange().await;
    holder.sync.round().await;
    assert_eq!(port_h.applied(), ["from a"]);

    // The holder's harness now exports the row it was given: nothing new for anyone.
    holder.sync.round().await;
    assert!(
        !holder.woke_exchange().await,
        "an applied row was exported back"
    );
    assert_eq!(a.exchange(&holder).await, 0);
    a.sync.round().await;
    assert!(port_a.applied().is_empty());
    assert_eq!(port_h.applied(), ["from a"]);

    let exports = port_h.exports();
    holder.sync.round().await;
    assert_eq!(
        port_h.exports(),
        exports,
        "an unmoved identity is not exported"
    );
}

/// A member and the holder of one group, each with its harness.
struct Pair {
    a: Machine,
    holder: Machine,
    port_a: Arc<FakePort>,
    port_h: Arc<FakePort>,
    _dirs: [tempfile::TempDir; 2],
}

impl Pair {
    async fn new() -> Self {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let (port_a, port_h) = (FakePort::new("fake"), FakePort::new("fake"));
        let a = Machine::new("a", "work", dirs[0].path(), vec![port_a.clone()]).await;
        let holder = Machine::new("h", "work", dirs[1].path(), vec![port_h.clone()]).await;
        Self {
            a,
            holder,
            port_a,
            port_h,
            _dirs: dirs,
        }
    }

    async fn settle(&self) {
        for _ in 0..3 {
            self.a.sync.round().await;
            self.holder.sync.round().await;
            self.a.exchange(&self.holder).await;
        }
        self.a.sync.round().await;
        self.holder.sync.round().await;
    }
}

const NOTE: &str = "notes/x.md";

fn edit(content: &str, parent: &str, origin: &str, at: u32) -> AgentMemoryRow {
    AgentMemoryRow {
        parent_sha256: Some(ferryx_hub::usage::sha256_hex(parent)),
        ..row(NOTE, content, origin, at)
    }
}

#[tokio::test]
async fn a_reverted_memory_goes_back_on_every_machine() {
    let pair = Pair::new().await;
    pair.port_a.change(row(NOTE, "one", "a", 1));
    pair.settle().await;
    pair.port_a.change(edit("two", "one", "a", 2));
    pair.settle().await;
    assert_eq!(pair.port_h.text(NOTE).as_deref(), Some("two"));

    pair.port_a.change(edit("one", "two", "a", 3));
    pair.settle().await;

    assert_eq!(pair.port_h.text(NOTE).as_deref(), Some("one"));
    assert_eq!(pair.port_a.text(NOTE).as_deref(), Some("one"));
}

/// The harness said it only kept the other version beside its own, so what it writes next does not
/// replace that version, here or on the other machine.
#[tokio::test]
async fn an_edit_after_a_conflict_leaves_the_other_version_alone() {
    let pair = Pair::new().await;
    pair.port_a.change(row(NOTE, "base", "a", 1));
    pair.settle().await;
    pair.port_a.change(edit("from a", "base", "a", 2));
    pair.port_h.change(edit("from h", "base", "h", 2));
    pair.settle().await;
    assert_eq!(pair.port_a.beside(), ["from h"]);
    assert_eq!(pair.port_h.beside(), ["from a"]);

    pair.port_a.change(edit("from a, again", "from a", "a", 3));
    pair.settle().await;

    assert_eq!(pair.port_h.text(NOTE).as_deref(), Some("from h"));
    assert_eq!(pair.port_h.beside(), ["from a, again"]);
    for machine in [&pair.a, &pair.holder] {
        let shown = sync::summary(&machine.store, &bot("work")).await.unwrap();
        assert_eq!(shown[0].conflicts, 1, "the owner can see it");
    }
}

#[tokio::test]
async fn keeping_the_own_text_of_a_conflict_reaches_the_other_machine() {
    let pair = Pair::new().await;
    pair.port_a.change(row(NOTE, "base", "a", 1));
    pair.settle().await;
    pair.port_a.change(edit("from a", "base", "a", 2));
    pair.port_h.change(edit("from h", "base", "h", 2));
    pair.settle().await;
    assert_eq!(pair.port_a.text(NOTE).as_deref(), Some("from a"));

    // The owner removes the copy beside "from h": the same text, as a new event.
    let mut kept = row(NOTE, "from h", "h", 3);
    kept.supersedes = vec![row(NOTE, "from a", "a", 2)]
        .iter()
        .map(named)
        .collect();
    pair.port_h.change(kept);
    pair.settle().await;

    for (machine, port) in [(&pair.a, &pair.port_a), (&pair.holder, &pair.port_h)] {
        assert_eq!(port.text(NOTE).as_deref(), Some("from h"));
        let shown = sync::summary(&machine.store, &bot("work")).await.unwrap();
        assert_eq!(shown[0].conflicts, 0);
    }
    let applied = (pair.port_a.applied(), pair.port_h.applied());
    pair.settle().await;
    assert_eq!((pair.port_a.applied(), pair.port_h.applied()), applied);
    assert_eq!(pair.a.exchange(&pair.holder).await, 0);
}

fn named(row: &AgentMemoryRow) -> sync::Ancestor {
    sync::Ancestor {
        content_sha256: row.content_sha256.clone(),
        deleted: row.deleted,
        hlc: row.hlc.clone(),
    }
}

#[tokio::test]
async fn a_batch_has_a_row_limit_and_is_halved_when_it_takes_too_long() {
    let pair = Pair::new().await;
    for n in 0..450 {
        pair.port_a
            .change(row(&format!("notes/{n}.md"), "x", "a", n + 1));
    }
    pair.a.sync.round().await;
    // Until its first round the holder says it syncs no harness, and is sent no rows.
    pair.holder.sync.round().await;
    assert_eq!(pair.a.exchange(&pair.holder).await, 450);
    pair.port_h.most_rows.store(100, Ordering::SeqCst);

    pair.holder.sync.round().await;
    let error = &pair.holder.harness("fake").identity_errors[PROJECT];
    assert!(error.starts_with(TIMED_OUT), "{error}");
    pair.holder.sync.round().await;

    let batches = pair.port_h.batches.lock().unwrap().clone();
    assert_eq!(batches, [200, 100, 100, 100, 100, 50]);
    assert!(pair.holder.harness("fake").identity_errors.is_empty());
}

#[tokio::test]
async fn a_harness_is_named_before_its_first_round_and_its_identities_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let machine = Machine::new("a", "work", dir.path(), vec![FakePort::new("fake")]).await;
    let before = machine.harness("fake");
    assert_eq!((before.enabled, before.error), (false, None));

    machine.sync.round().await;

    let after = machine.harness("fake");
    assert!(after.enabled);
    assert_eq!(after.identities, [PROJECT.to_owned()].into());
}

#[tokio::test]
async fn a_refused_row_is_offered_again_in_the_next_round() {
    let pair = Pair::new().await;
    pair.port_h.refusing.store(true, Ordering::SeqCst);
    pair.port_a.change(row(NOTE, "one", "a", 1));
    pair.settle().await;
    let shown = sync::summary(&pair.holder.store, &bot("work")).await;
    assert_eq!(shown.unwrap()[0].refused, 1);

    pair.port_h.refusing.store(false, Ordering::SeqCst);
    pair.holder.sync.round().await;

    assert_eq!(pair.port_h.text(NOTE).as_deref(), Some("one"));
    let shown = sync::summary(&pair.holder.store, &bot("work")).await;
    assert_eq!(shown.unwrap()[0].refused, 0);
}

#[tokio::test]
async fn what_a_harness_cannot_share_is_in_its_status() {
    let dir = tempfile::tempdir().unwrap();
    let port = FakePort::new("fake");
    let machine = Machine::new("a", "work", dir.path(), vec![port.clone()]).await;
    port.left_out.store(2, Ordering::SeqCst);
    port.unreadable
        .lock()
        .unwrap()
        .insert("broken".into(), "UNREADABLE: why".into());
    port.change(row(NOTE, "one", "a", 1));
    // The store takes no secret either.
    port.change(row("notes/s.md", "api_key = abcdef", "a", 2));

    machine.sync.round().await;
    machine.sync.round().await;

    let status = machine.harness("fake");
    assert!(status.enabled);
    assert_eq!(status.left_out, [(PROJECT.to_owned(), 3)].into());
    assert_eq!(status.identity_errors["broken"], "UNREADABLE: why");
}

#[tokio::test]
async fn a_failing_harness_is_disabled_alone_and_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let (good, bad) = (FakePort::new("good"), FakePort::new("bad"));
    let machine = Machine::new("a", "work", dir.path(), vec![bad.clone(), good.clone()]).await;
    bad.break_with(Some(PortError::new("MHC_TOO_OLD", "mhc too old")));
    good.change(row("notes/x.md", "from a", "a", 1));

    machine.sync.round().await;
    let status = machine.harness("bad");
    assert!(!status.enabled);
    assert_eq!(status.error.as_deref(), Some("MHC_TOO_OLD: mhc too old"));
    assert_eq!(machine.supported(), ["good"]);
    let rows = sync::summary(&machine.store, &bot("work")).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].harness, "good");

    bad.break_with(None);
    machine.woke_exchange().await;
    machine.sync.round().await;
    assert_eq!(machine.supported(), ["bad", "good"]);
    assert_eq!(machine.harness("bad").error, None);
    assert!(
        machine.woke_exchange().await,
        "peers must learn that the harness is supported again"
    );
}

#[tokio::test]
async fn a_harness_that_lists_no_identities_deletes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let port = FakePort::new("fake");
    let machine = Machine::new("a", "work", dir.path(), vec![port.clone()]).await;
    port.change(row("notes/x.md", "from a", "a", 1));
    machine.sync.round().await;
    let before = sync::summary(&machine.store, &bot("work")).await.unwrap();

    port.break_with(Some(PortError::new("IDENTITIES_EMPTY", "none listed")));
    machine.sync.round().await;

    assert_eq!(
        machine.harness("fake").error.as_deref(),
        Some("IDENTITIES_EMPTY: none listed")
    );
    let after = sync::summary(&machine.store, &bot("work")).await.unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].memories, 1);
    assert_eq!(after, before);
}

/// The harness keeps one copy of a project's memory whatever bot is hosted, so what group alpha
/// put there is still in it after the switch.
#[tokio::test]
async fn after_a_bot_switch_nothing_of_the_old_group_reaches_the_new_one() {
    let (dir, dir_alpha, dir_beta) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (port, port_alpha, port_beta) = (
        FakePort::new("fake"),
        FakePort::new("fake"),
        FakePort::new("fake"),
    );
    let alpha_holder =
        Machine::new("ha", "alpha", dir_alpha.path(), vec![port_alpha.clone()]).await;
    let beta_holder = Machine::new("hb", "beta", dir_beta.path(), vec![port_beta.clone()]).await;
    port_alpha.change(row("notes/alpha.md", "alpha only", "ha", 1));
    alpha_holder.sync.round().await;
    beta_holder.sync.round().await;

    let in_alpha = Machine::new("a", "alpha", dir.path(), vec![port.clone()]).await;
    in_alpha.sync.round().await;
    in_alpha.exchange(&alpha_holder).await;
    in_alpha.sync.round().await;
    assert_eq!(port.applied(), ["alpha only"]);

    let in_beta = Machine::new("a", "beta", dir.path(), vec![port.clone()]).await;
    in_beta.sync.round().await;
    assert_eq!(in_beta.exchange(&beta_holder).await, 0);
    beta_holder.sync.round().await;
    assert!(port_beta.applied().is_empty());

    // What the machine learns after the switch is the new group's.
    port.change(row("notes/beta.md", "beta only", "a", 2));
    in_beta.sync.round().await;
    assert_eq!(in_beta.exchange(&beta_holder).await, 1);
    beta_holder.sync.round().await;
    assert_eq!(port_beta.applied(), ["beta only"]);
}

#[tokio::test]
async fn a_switch_during_a_round_applies_nothing_more_of_the_old_group() {
    let (dir_a, dir_h) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (port_a, port_h) = (FakePort::new("fake"), FakePort::new("fake"));
    let a = Machine::new("a", "work", dir_a.path(), vec![port_a.clone()]).await;
    let holder = Machine::new("h", "work", dir_h.path(), vec![port_h.clone()]).await;
    port_h.change(row("notes/x.md", "from h", "h", 1));
    holder.sync.round().await;
    a.sync.round().await;
    a.exchange(&holder).await;

    port_a.change(row("notes/y.md", "from a", "a", 2));
    *port_a.stop_in_export.lock().unwrap() = Some(a.stop.clone());
    a.sync.round().await;
    assert!(port_a.applied().is_empty());
}

#[tokio::test]
async fn an_unreadable_store_of_another_group_stops_the_sync() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("supervisor-memory-other.sqlite"),
        "not a database, and long enough to be read as a broken header".repeat(20),
    )
    .unwrap();
    let port = FakePort::new("fake");
    let machine = Machine::new("a", "work", dir.path(), vec![port.clone()]).await;
    port.change(row("notes/x.md", "from a", "a", 1));
    machine.sync.round().await;
    assert!(!machine.harness("fake").enabled);
    assert_eq!(port.exports(), 0);
}

struct FakeRounds(mpsc::UnboundedSender<Instant>);

#[async_trait]
impl Rounds for FakeRounds {
    async fn round(&self) {
        self.0.send(Instant::now()).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn rounds_run_at_start_after_a_debounce_at_once_for_peers_and_on_the_tick() {
    let (rounds, mut seen) = mpsc::unbounded_channel();
    let (changed, incoming) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (stop, stopped) = watch::channel(false);
    let driver = tokio::spawn({
        let (changed, incoming) = (Arc::clone(&changed), Arc::clone(&incoming));
        async move { run(&FakeRounds(rounds), changed, incoming, stopped).await }
    });
    let start = seen.recv().await.unwrap();

    // Two commits within the window are one round, counted from the first.
    changed.notify_one();
    // The driver sees the first commit before the clock moves.
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(2)).await;
    changed.notify_one();
    let first = seen.recv().await.unwrap();
    assert_eq!(first - start, DEBOUNCE);

    incoming.notify_one();
    let second = seen.recv().await.unwrap();
    assert_eq!(second, first, "a peer's rows wait for nothing");

    let third = seen.recv().await.unwrap();
    assert_eq!(third - second, TICK);

    stop.send(true).unwrap();
    driver.await.unwrap();
    assert!(seen.recv().await.is_none());
}

#[test]
fn only_a_finished_ref_update_counts_as_a_commit() {
    use notify::event::{AccessKind, CreateKind, EventKind, ModifyKind};
    let event = |kind, path: &str| notify::Event::new(kind).add_path(path.into());
    let create = EventKind::Create(CreateKind::File);
    assert!(!is_commit(&event(create, "heads/main.lock")));
    assert!(!is_commit(&event(
        EventKind::Access(AccessKind::Any),
        "heads/main"
    )));
    assert!(is_commit(&event(
        EventKind::Modify(ModifyKind::Any),
        "heads/main"
    )));
}

/// The real watch: a file that lands in a watched directory wakes the driver.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_in_a_watched_directory_is_a_signal() {
    let dir = tempfile::tempdir().unwrap();
    let heads = dir.path().canonicalize().unwrap();
    let changed = Arc::new(Notify::new());
    let watch = NotifyWatch::new(Arc::clone(&changed));
    watch.set([heads.clone()].into()).await;
    std::fs::write(heads.join("main"), "abc").unwrap();
    tokio::time::timeout(Duration::from_secs(20), changed.notified())
        .await
        .expect("the write must be signalled");
}
