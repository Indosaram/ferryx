use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferryx_hub::sync::AgentMemoryKey;
use tokio::sync::mpsc;

use super::super::agent_memory_claude::tests::clone_with_session;
use super::*;

const PROJECT: &str = "ferryx-787dc34f";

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

/// A machine whose Claude Code and Codex keep their memory in temporary folders.
struct RealMachine {
    machine: Machine,
    /// Claude Code's memory folder of the project.
    claude: PathBuf,
    /// Codex's memory folder.
    codex: PathBuf,
    dir: tempfile::TempDir,
}

impl RealMachine {
    async fn new(id: &'static str, checkout: &str, codex: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let claude = clone_with_session(&dir.path().join("claude"), dir.path(), checkout);
        let memories = dir.path().join("codex/memories");
        if codex {
            std::fs::create_dir_all(memories.join("extensions/ad_hoc/notes")).unwrap();
        }
        Self {
            machine: Self::start(id, dir.path(), "claude").await,
            claude,
            codex: memories,
            dir,
        }
    }

    /// The driver of a machine whose files are in `dir`, with Claude Code's config in `config`.
    async fn start(id: &'static str, dir: &Path, config: &str) -> Machine {
        let (data, states) = (dir.join("data"), dir.join("states"));
        std::fs::create_dir_all(&data).unwrap();
        let ports: Vec<Arc<dyn AgentMemoryPort>> = vec![
            Arc::new(super::super::agent_memory_claude::ClaudePort::at(
                dir.join(config),
                false,
                &states,
                id,
            )),
            Arc::new(super::super::agent_memory_codex::CodexPort::at(
                dir.join("codex"),
                &states,
                id,
            )),
            Arc::new(Unsupported(HarnessKind::Cursor)),
        ];
        Machine::new(id, "work", &data, ports).await
    }

    /// The texts of Claude Code's memory without the index.
    fn topics(&self) -> BTreeSet<String> {
        let mut files = Self::files(&self.claude);
        files.remove("MEMORY.md");
        files.into_values().collect()
    }

    fn index(&self) -> String {
        std::fs::read_to_string(self.claude.join("MEMORY.md")).unwrap()
    }

    fn copies(&self) -> Vec<String> {
        let files = Self::files(&self.claude).into_keys();
        files
            .filter(|name| name.contains(".sync-conflict-"))
            .collect()
    }

    fn remove_copies(&self) {
        for copy in self.copies() {
            std::fs::remove_file(self.claude.join(copy)).unwrap();
        }
    }

    async fn conflicts(&self) -> i64 {
        let summary = sync::summary(&self.machine.store, &bot("work")).await;
        summary.unwrap().iter().map(|of| of.conflicts).sum()
    }

    async fn refused(&self) -> i64 {
        let summary = sync::summary(&self.machine.store, &bot("work")).await;
        summary.unwrap().iter().map(|of| of.refused).sum()
    }

    fn note(&self, name: &str, text: &str) {
        std::fs::write(self.notes_dir().join(name), text).unwrap();
    }

    fn notes_dir(&self) -> PathBuf {
        self.codex.join("extensions/ad_hoc/notes")
    }

    fn topic(&self, name: &str, text: &str) {
        std::fs::create_dir_all(&self.claude).unwrap();
        std::fs::write(self.claude.join(name), text).unwrap();
    }

    /// The files in `dir` with their texts.
    fn files(dir: &Path) -> BTreeMap<String, String> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return BTreeMap::new();
        };
        entries
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                (name, std::fs::read_to_string(entry.path()).unwrap())
            })
            .collect()
    }
}

/// Rounds of every machine through the holder (the last one) until rows stop moving.
async fn settle_all(machines: &[RealMachine]) {
    let (holder, members) = machines.split_last().unwrap();
    // What a machine supports is known after its first round, and what a member pulled is applied
    // in its next one.
    for _ in 0..6 {
        for member in members {
            member.machine.sync.round().await;
            member.machine.exchange(&holder.machine).await;
        }
        holder.machine.sync.round().await;
    }
}

#[tokio::test]
async fn notes_of_three_codex_machines_reach_each_other_once_and_never_come_back() {
    let machines = [
        RealMachine::new("a", "work/ferryx", true).await,
        RealMachine::new("b", "code/ferryx", true).await,
        RealMachine::new("h", "ferryx", true).await,
    ];
    for (n, machine) in machines.iter().enumerate() {
        machine.note(
            &format!("2026-12-2{n}T10-00-00-note.md"),
            &format!("from {n}\n"),
        );
    }
    settle_all(&machines).await;

    let expected = BTreeSet::from(["from 0\n", "from 1\n", "from 2\n"].map(str::to_owned));
    let mut listings = Vec::new();
    for machine in &machines {
        let notes = RealMachine::files(&machine.notes_dir());
        assert_eq!(notes.len(), 3, "{:?}", notes.keys());
        assert_eq!(notes.values().cloned().collect::<BTreeSet<_>>(), expected);
        listings.push(notes);
    }

    settle_all(&machines).await;
    for (machine, listing) in machines.iter().zip(&listings) {
        assert_eq!(RealMachine::files(&machine.notes_dir()), *listing);
        let summary = sync::summary(&machine.machine.store, &bot("work"))
            .await
            .unwrap();
        assert_eq!((summary[0].memories, summary[0].conflicts), (3, 0));
    }

    // The owner of a note deletes it everywhere, a machine that only has it here.
    std::fs::remove_file(machines[0].notes_dir().join("2026-12-20T10-00-00-note.md")).unwrap();
    let copy = RealMachine::files(&machines[1].notes_dir())
        .into_iter()
        .find(|(_, text)| text == "from 2\n")
        .unwrap();
    std::fs::remove_file(machines[1].notes_dir().join(copy.0)).unwrap();
    settle_all(&machines).await;
    let counts = machines
        .each_ref()
        .map(|machine| RealMachine::files(&machine.notes_dir()).len());
    assert_eq!(counts, [2, 1, 2]);
}

#[tokio::test]
async fn claude_code_topics_travel_between_checkouts_at_different_paths() {
    let machines = [
        RealMachine::new("a", "work/ferryx", false).await,
        RealMachine::new("b", "code/ferryx-main", false).await,
        RealMachine::new("h", "ferryx", false).await,
    ];
    machines[0].topic("deploy.md", "to the mini\n");
    machines[0].topic("MEMORY.md", "- [Deploy](deploy.md) — where\nonly on a\n");
    machines[1].topic("style.md", "short\n");
    machines[1].topic("MEMORY.md", "- [Style](style.md) — how\n");
    settle_all(&machines).await;

    let topics = |machine: &RealMachine| {
        let mut files = RealMachine::files(&machine.claude);
        let index = files.remove("MEMORY.md").unwrap();
        (files, index)
    };
    let files = BTreeMap::from([
        ("deploy.md".to_owned(), "to the mini\n".to_owned()),
        ("style.md".to_owned(), "short\n".to_owned()),
    ]);
    for (machine, own) in machines.iter().zip(["only on a", "", ""]) {
        let (found, index) = topics(machine);
        assert_eq!(found, files);
        assert!(index.contains("- [Deploy](deploy.md) — where\n"), "{index}");
        assert!(index.contains("- [Style](style.md) — how\n"), "{index}");
        assert!(index.contains(own));
        assert_eq!(index.lines().count(), 2 + usize::from(!own.is_empty()));
    }

    // An edit and a delete made elsewhere, while h is not there, arrive as what they are.
    machines[1].topic("deploy.md", "to the studio\n");
    std::fs::remove_file(machines[0].claude.join("style.md")).unwrap();
    settle_all(&machines).await;
    for machine in &machines {
        let (found, index) = topics(machine);
        let expected = BTreeMap::from([("deploy.md".to_owned(), "to the studio\n".to_owned())]);
        assert_eq!(found, expected);
        // On a, where the file was deleted, the line is the owner's to remove.
        let dangling = index.contains("style.md");
        assert_eq!(dangling, machine.machine.id == "a", "{index}");
    }
}

#[tokio::test]
async fn a_conflict_settled_on_one_machine_is_settled_on_all() {
    let machines = [
        RealMachine::new("a", "a", false).await,
        RealMachine::new("b", "b", false).await,
        RealMachine::new("h", "h", false).await,
    ];
    machines[0].topic("t.md", "from a\n");
    machines[1].topic("t.md", "from b\n");
    settle_all(&machines).await;
    let copies = |machine: &RealMachine| {
        let files = RealMachine::files(&machine.claude).into_keys();
        files
            .filter(|name| name.contains(".sync-conflict-"))
            .collect::<Vec<_>>()
    };
    assert_eq!(copies(&machines[0]).len(), 1);

    std::fs::remove_file(machines[0].claude.join(&copies(&machines[0])[0])).unwrap();
    settle_all(&machines).await;

    for machine in &machines {
        let files = RealMachine::files(&machine.claude);
        assert_eq!(files["t.md"], "from a\n");
        assert!(copies(machine).is_empty(), "{:?}", files.keys());
        let summary = sync::summary(&machine.machine.store, &bot("work"))
            .await
            .unwrap();
        assert!(summary.iter().all(|identity| identity.conflicts == 0));
    }
}

#[tokio::test]
async fn a_peer_without_codex_gets_no_codex_rows_and_the_other_harnesses_still_sync() {
    let machines = [
        RealMachine::new("a", "a", true).await,
        RealMachine::new("h", "h", false).await,
    ];
    machines[0].note("2026-12-20T10-00-00-note.md", "a note\n");
    machines[0].topic("t.md", "a topic\n");
    settle_all(&machines).await;

    let peer = &machines[1];
    assert_eq!(peer.machine.supported(), ["claude_code"]);
    assert!(!peer.codex.exists());
    let summary = sync::summary(&peer.machine.store, &bot("work"))
        .await
        .unwrap();
    assert!(summary
        .iter()
        .all(|identity| identity.harness == "claude_code"));
    assert_eq!(RealMachine::files(&peer.claude)["t.md"], "a topic\n");
    let error = |harness: &str| peer.machine.harness(harness).error.unwrap();
    assert!(error("codex").starts_with("NOT_INSTALLED:"));
    assert!(error("cursor").starts_with("UNSUPPORTED:"));
}

/// `count` machines, each with texts and index lines of its own for the same `topics` topics.
async fn machines_in_conflict(count: usize, topics: usize) -> Vec<RealMachine> {
    let mut machines = Vec::new();
    for id in ["a", "h", "b"].into_iter().take(count) {
        let machine = RealMachine::new(id, id, false).await;
        let mut index = String::new();
        for topic in 0..topics {
            machine.topic(&format!("t{topic}.md"), &format!("{topic} from {id}\n"));
            index += &format!("- [T](t{topic}.md) — line of {id}\n");
        }
        machine.topic("MEMORY.md", &index);
        machines.push(machine);
    }
    settle_all(&machines).await;
    let conflicts = 2 * topics * (count - 1);
    for machine in &machines {
        assert_eq!(machine.copies().len(), conflicts, "{}", machine.machine.id);
        assert_eq!(machine.conflicts().await, i64::try_from(conflicts).unwrap());
    }
    machines
}

#[tokio::test]
async fn removing_every_copy_at_once_settles_all_on_every_machine() {
    // Keeps the own text, takes the other one, or merges them.
    for (count, topics, whose) in [2, 3]
        .into_iter()
        .flat_map(|count| [1, 2, 3].map(|topics| (count, topics)))
        .flat_map(|(count, topics)| ["a", "h", "all"].map(|whose| (count, topics, whose)))
    {
        let machines = machines_in_conflict(count, topics).await;
        let a = &machines[0];
        if whose != "a" {
            for topic in 0..topics {
                a.topic(&format!("t{topic}.md"), &format!("{topic} from {whose}\n"));
            }
            let line = format!("line of {whose}");
            a.topic("MEMORY.md", &a.index().replace("line of a", &line));
        }
        a.remove_copies();
        let decided = RealMachine::files(&a.claude);
        assert_eq!(decided.len(), topics + 1);

        settle_all(&machines).await;

        for machine in &machines {
            let what = format!("{count} {topics} {whose} {}", machine.machine.id);
            assert_eq!(RealMachine::files(&machine.claude), decided, "{what}");
            assert_eq!(machine.conflicts().await, 0, "{what}");
            assert_eq!(machine.refused().await, 0, "{what}");
        }
    }
}

#[tokio::test]
async fn copies_removed_together_with_a_topic_are_settled_and_the_topic_is_deleted() {
    let machines = machines_in_conflict(3, 3).await;
    let a = &machines[0];
    a.remove_copies();
    std::fs::remove_file(a.claude.join("t2.md")).unwrap();

    settle_all(&machines).await;

    for machine in &machines {
        let id = machine.machine.id;
        assert_eq!(machine.topics(), set(&["0 from a\n", "1 from a\n"]), "{id}");
        assert_eq!(machine.conflicts().await, 0, "{id}");
    }
    assert!(!machines[1].index().contains("t2.md"));
}

#[tokio::test]
async fn copies_removed_with_the_whole_memory_settle_nothing() {
    for topics in [1, 2] {
        let machines = machines_in_conflict(2, topics).await;
        let a = &machines[0];
        let texts = |machine: &RealMachine| -> BTreeSet<String> {
            let files = RealMachine::files(&machine.claude).into_values();
            files
                .flat_map(|text| text.lines().map(str::to_owned).collect::<Vec<_>>())
                .collect()
        };
        let before = texts(a);
        for name in RealMachine::files(&a.claude).into_keys() {
            std::fs::remove_file(a.claude.join(name)).unwrap();
        }

        settle_all(&machines).await;

        for machine in &machines {
            assert_eq!(texts(machine), before, "{}", machine.machine.id);
            let conflicts = i64::try_from(2 * topics).unwrap();
            assert_eq!(machine.conflicts().await, conflicts);
        }
    }
}

#[tokio::test]
async fn a_conflict_two_machines_settle_differently_stays_one_until_one_of_them_does_again() {
    let machines = machines_in_conflict(3, 1).await;
    machines[0].remove_copies();
    settle_all(&machines).await;
    for (machine, id) in [(&machines[0], "a"), (&machines[2], "b")] {
        machine.topic("t0.md", &format!("0 by {id}\n"));
    }
    settle_all(&machines).await;
    machines[0].remove_copies();
    machines[2].remove_copies();

    settle_all(&machines).await;

    let disks = || -> Vec<_> {
        let folders = machines.iter().map(|machine| &machine.claude);
        folders.map(|folder| RealMachine::files(folder)).collect()
    };
    let after = disks();
    for machine in &machines {
        assert_eq!(machine.topics(), set(&["0 by a\n", "0 by b\n"]));
        assert_eq!(machine.conflicts().await, 1);
    }
    settle_all(&machines).await;
    assert_eq!(disks(), after, "nothing moves any more");

    machines[0].remove_copies();
    settle_all(&machines).await;
    for machine in &machines {
        assert_eq!(machine.topics(), set(&["0 by a\n"]));
        assert_eq!(machine.conflicts().await, 0);
    }
}

#[tokio::test]
async fn topics_merged_into_fewer_follow_what_they_were_when_they_are_the_same_files() {
    for same_files in [true, false] {
        let machines = [
            RealMachine::new("a", "a", false).await,
            RealMachine::new("b", "b", false).await,
            RealMachine::new("h", "h", false).await,
        ];
        let a = &machines[0];
        for topic in 0..5 {
            a.topic(&format!("t{topic}.md"), &format!("{topic}\n"));
        }
        settle_all(&machines).await;

        for topic in 0..5 {
            let name = format!("t{topic}.md");
            if topic >= 2 || !same_files {
                std::fs::remove_file(a.claude.join(&name)).unwrap();
            }
            if topic < 2 {
                a.topic(&name, &format!("{topic}, merged\n"));
            }
        }
        settle_all(&machines).await;

        for machine in &machines {
            let files = RealMachine::files(&machine.claude);
            // What was deleted with most of the others comes back.
            for topic in 2..5 {
                assert_eq!(files[&format!("t{topic}.md")], format!("{topic}\n"));
            }
            let texts = machine.topics();
            for topic in 0..2 {
                assert!(texts.contains(&format!("{topic}, merged\n")));
                // Under a new file it may be another memory: both stay.
                assert_eq!(texts.contains(&format!("{topic}\n")), !same_files);
            }
            assert_eq!(machine.conflicts().await, if same_files { 0 } else { 2 });
        }
    }
}

#[tokio::test]
async fn an_index_line_ends_with_its_topic_and_a_machine_that_joins_late_refuses_nothing() {
    for in_conflict in [false, true] {
        let mut machines = vec![
            RealMachine::new("a", "a", false).await,
            RealMachine::new("h", "h", false).await,
        ];
        for machine in &machines {
            machine.topic("t.md", "t\n");
            machine.topic("u.md", "u\n");
            let id = if in_conflict { machine.machine.id } else { "a" };
            machine.topic("MEMORY.md", &format!("- [T](t.md) — line of {id}\n"));
        }
        settle_all(&machines).await;
        let a = &machines[0];
        assert_eq!(a.copies().len(), usize::from(in_conflict));
        if !in_conflict {
            // The line goes a while before its topic.
            a.topic("MEMORY.md", "# Notes\n");
            settle_all(&machines).await;
        }
        std::fs::remove_file(a.claude.join("t.md")).unwrap();
        settle_all(&machines).await;
        for machine in &machines {
            let what = format!("{in_conflict} {}", machine.machine.id);
            assert_eq!(machine.topics(), set(&["u\n"]), "before c joins: {what}");
        }

        machines.insert(0, RealMachine::new("c", "c", false).await);
        settle_all(&machines).await;

        for machine in &machines {
            let what = format!("{in_conflict} {}", machine.machine.id);
            assert_eq!(machine.topics(), set(&["u\n"]), "{what}");
            assert_eq!(machine.conflicts().await, 0, "{what}");
            assert_eq!(machine.refused().await, 0, "{what}");
        }
        assert!(!machines[2].index().contains("t.md"));
    }
}

/// The machines a, b and h with the topic `t.md` as `texts` say and one more.
async fn machines_with(texts: [&str; 3]) -> [RealMachine; 3] {
    let machines = [
        RealMachine::new("a", "a", false).await,
        RealMachine::new("b", "b", false).await,
        RealMachine::new("h", "h", false).await,
    ];
    for (machine, text) in machines.iter().zip(texts) {
        machine.topic("t.md", text);
        machine.topic("u.md", "u\n");
    }
    settle_all(&machines).await;
    machines
}

#[tokio::test]
async fn a_text_every_machine_had_before_the_first_sync_is_deleted_by_any_of_them() {
    for deleter in 0..3 {
        let machines = machines_with(["t\n"; 3]).await;
        std::fs::remove_file(machines[deleter].claude.join("t.md")).unwrap();
        settle_all(&machines).await;
        for machine in &machines {
            let what = format!("{deleter} {}", machine.machine.id);
            assert_eq!(machine.topics(), set(&["u\n"]), "{what}");
        }
    }
}

#[tokio::test]
async fn a_conflict_with_a_text_two_machines_had_is_settled_by_any_of_them() {
    let texts = ["two\n", "two\n", "one\n"];
    for (settler, text) in texts.into_iter().enumerate() {
        let machines = machines_with(texts).await;
        for machine in &machines {
            assert_eq!(machine.copies().len(), 1);
        }
        machines[settler].remove_copies();
        settle_all(&machines).await;
        for machine in &machines {
            let what = format!("{settler} {}", machine.machine.id);
            assert_eq!(machine.topics(), set(&[text, "u\n"]), "{what}");
            assert_eq!(machine.conflicts().await, 0, "{what}");
        }
    }
}

fn set(texts: &[&str]) -> BTreeSet<String> {
    texts.iter().map(|text| (*text).to_owned()).collect()
}

#[tokio::test]
async fn a_claude_memory_that_was_cleared_comes_back_and_deletes_nothing() {
    for (folder_too, fresh) in [(false, None), (true, None), (true, Some("fresh\n"))] {
        let machines = [
            RealMachine::new("a", "a", false).await,
            RealMachine::new("b", "b", false).await,
            RealMachine::new("h", "h", false).await,
        ];
        machines[0].topic("one.md", "one\n");
        machines[0].topic("two.md", "two\n");
        machines[0].topic("MEMORY.md", "- [One](one.md) — first\n");
        machines[1].topic("three.md", "three\n");
        settle_all(&machines).await;
        let all = set(&["one\n", "two\n", "three\n"]);
        assert!(machines.iter().all(|machine| machine.topics() == all));

        // The owner cleans up while the driver does not look, and Claude Code starts again.
        let a = &machines[0];
        if folder_too {
            std::fs::remove_dir_all(a.claude.parent().unwrap()).unwrap();
            clone_with_session(&a.dir.path().join("claude"), a.dir.path(), "a");
            std::fs::create_dir(&a.claude).unwrap();
        } else {
            for name in RealMachine::files(&a.claude).into_keys() {
                std::fs::remove_file(a.claude.join(name)).unwrap();
            }
        }
        let mut expected = all;
        if let Some(text) = fresh {
            a.topic("one.md", text);
            expected.insert(text.to_owned());
        }
        settle_all(&machines).await;

        for machine in &machines {
            assert_eq!(machine.topics(), expected, "{}", machine.machine.id);
            assert_eq!(machine.copies().len(), usize::from(fresh.is_some()));
            assert_eq!(machine.conflicts().await, i64::from(fresh.is_some()));
            assert!(machine.index().contains("- [One](one.md) — first\n"));
        }
        if let Some(text) = fresh {
            let one = std::fs::read_to_string(a.claude.join("one.md")).unwrap();
            assert_eq!(one, text);
        }

        // One deliberate delete still travels.
        std::fs::remove_file(a.claude.join("two.md")).unwrap();
        settle_all(&machines).await;
        expected.remove("two\n");
        for machine in &machines {
            assert_eq!(machine.topics(), expected, "{}", machine.machine.id);
        }
    }
}

#[tokio::test]
async fn a_codex_memory_that_was_cleared_comes_back_when_a_peer_note_arrives() {
    let machines = [
        RealMachine::new("a", "a", true).await,
        RealMachine::new("b", "b", true).await,
        RealMachine::new("h", "h", true).await,
    ];
    let own = ["2026-12-20T10-00-00-one.md", "2026-12-20T10-00-01-two.md"];
    machines[0].note(own[0], "one\n");
    machines[0].note(own[1], "two\n");
    settle_all(&machines).await;

    for entry in std::fs::read_dir(&machines[0].codex).unwrap() {
        std::fs::remove_dir_all(entry.unwrap().path()).unwrap();
    }
    machines[1].note("2026-12-21T10-00-00-three.md", "three\n");
    settle_all(&machines).await;

    let texts = |machine: &RealMachine| -> BTreeSet<String> {
        RealMachine::files(&machine.notes_dir())
            .into_values()
            .collect()
    };
    for machine in &machines {
        let id = machine.machine.id;
        assert_eq!(texts(machine), set(&["one\n", "two\n", "three\n"]), "{id}");
        assert_eq!(machine.conflicts().await, 0);
    }

    // The own notes are own again: one that is deleted is deleted everywhere.
    std::fs::remove_file(machines[0].notes_dir().join(own[0])).unwrap();
    settle_all(&machines).await;
    for machine in &machines {
        assert_eq!(texts(machine), set(&["two\n", "three\n"]));
    }
}

#[tokio::test]
async fn a_clone_on_a_disk_that_is_away_keeps_its_place_and_another_clone_replaces_no_text() {
    let machines = [
        RealMachine::new("a", "disk/one", false).await,
        RealMachine::new("h", "h", false).await,
    ];
    let [a, h] = &machines;
    let base = a.dir.path();
    a.topic("t.md", "of one\n");
    settle_all(&machines).await;
    // Said also while there is no other clone.
    std::fs::rename(base.join("disk"), base.join("away")).unwrap();
    settle_all(&machines).await;
    let status = a.machine.harness("claude_code");
    assert!(status.identity_errors[PROJECT].starts_with("CHECKOUT_AWAY:"));
    std::fs::rename(base.join("away"), base.join("disk")).unwrap();
    settle_all(&machines).await;
    let status = a.machine.harness("claude_code");
    assert!(status.identity_errors.is_empty());
    let second = clone_with_session(&base.join("claude"), base, "two");
    std::fs::create_dir(&second).unwrap();
    std::fs::write(second.join("t.md"), "of two\n").unwrap();

    std::fs::rename(base.join("disk"), base.join("away")).unwrap();
    h.topic("t.md", "of one, edited\n");
    settle_all(&machines).await;
    let status = a.machine.harness("claude_code");
    assert!(status.identity_errors[PROJECT].starts_with("CHECKOUT_AWAY:"));
    assert_eq!(h.topics(), set(&["of one, edited\n"]));
    assert_eq!(RealMachine::files(&second)["t.md"], "of two\n");

    std::fs::rename(base.join("away"), base.join("disk")).unwrap();
    settle_all(&machines).await;
    assert_eq!(a.topics(), set(&["of one, edited\n"]));
    assert_eq!((a.conflicts().await, h.conflicts().await), (0, 0));

    // Deleted, not away: the second clone takes over, and its text is no successor.
    std::fs::write(base.join("disk/other"), "").unwrap();
    std::fs::remove_dir_all(base.join("disk/one")).unwrap();
    settle_all(&machines).await;
    let both = set(&["of one, edited\n", "of two\n"]);
    let theirs: BTreeSet<String> = RealMachine::files(&second)
        .into_iter()
        .filter(|(name, _)| name != "MEMORY.md")
        .map(|(_, text)| text)
        .collect();
    assert_eq!((h.topics(), theirs), (both.clone(), both));
    let kept = std::fs::read_to_string(h.claude.join("t.md")).unwrap();
    assert_eq!(kept, "of one, edited\n");
    assert_eq!((a.conflicts().await, h.conflicts().await), (1, 1));
}

#[tokio::test]
async fn another_config_folder_and_back_puts_no_old_text_over_newer_text() {
    let mut machines = [
        RealMachine::new("a", "a", false).await,
        RealMachine::new("h", "h", false).await,
    ];
    machines[0].topic("t.md", "old\n");
    machines[0].topic("u.md", "u\n");
    settle_all(&machines).await;

    let base = machines[0].dir.path().to_owned();
    let first = machines[0].claude.clone();
    machines[0].claude = clone_with_session(&base.join("claude2"), &base, "a");
    machines[0].machine = RealMachine::start("a", &base, "claude2").await;
    settle_all(&machines).await;
    assert_eq!(machines[0].topics(), set(&["old\n", "u\n"]));
    machines[1].topic("t.md", "new\n");
    settle_all(&machines).await;
    assert_eq!(machines[0].topics(), set(&["new\n", "u\n"]));

    std::fs::remove_file(first.join("u.md")).unwrap();
    machines[0].claude = first;
    machines[0].machine = RealMachine::start("a", &base, "claude").await;
    settle_all(&machines).await;
    for machine in &machines {
        assert_eq!(machine.topics(), set(&["new\n", "u\n"]));
        assert_eq!(machine.conflicts().await, 0);
    }
}

#[tokio::test]
async fn an_index_line_written_on_two_machines_is_kept_on_all_until_it_is_settled() {
    let machines = [
        RealMachine::new("a", "a", false).await,
        RealMachine::new("b", "b", false).await,
        RealMachine::new("h", "h", false).await,
    ];
    let lines = ["- [T](t.md) — what a knows", "- [T](t.md) — what b knows"];
    for (machine, line) in machines.iter().zip(lines) {
        machine.topic("t.md", "text\n");
        machine.topic("MEMORY.md", &format!("{line}\n"));
    }
    settle_all(&machines).await;

    for machine in &machines {
        let files = RealMachine::files(&machine.claude);
        let all: String = files.values().cloned().collect();
        for line in lines {
            assert!(all.contains(line), "{}: {files:?}", machine.machine.id);
        }
        assert_eq!(machine.conflicts().await, 1);
    }
    assert_eq!(machines[0].index(), format!("{}\n", lines[0]));
    assert_eq!(machines[1].index(), format!("{}\n", lines[1]));

    let copy = machines[0].claude.join(&machines[0].copies()[0]);
    std::fs::remove_file(copy).unwrap();
    settle_all(&machines).await;
    for machine in &machines {
        assert_eq!(machine.index(), format!("{}\n", lines[0]));
        assert!(machine.copies().is_empty());
        assert_eq!(machine.conflicts().await, 0);
    }
}

#[tokio::test]
async fn a_machine_that_joins_late_gets_the_line_of_a_topic_edited_since() {
    let mut machines = vec![
        RealMachine::new("a", "a", false).await,
        RealMachine::new("h", "h", false).await,
    ];
    let line = "- [T](t.md) — read first\n";
    machines[0].topic("t.md", "one\n");
    machines[0].topic("MEMORY.md", line);
    settle_all(&machines).await;
    machines[0].topic("t.md", "two\n");
    settle_all(&machines).await;

    machines.insert(0, RealMachine::new("c", "c", false).await);
    settle_all(&machines).await;

    assert_eq!(machines[0].topics(), set(&["two\n"]));
    assert_eq!(machines[0].index(), line);
}

#[test]
fn every_registered_harness_has_a_status() {
    let dir = tempfile::tempdir().unwrap();
    let ids: Vec<&str> = ports(dir.path(), dir.path(), "a")
        .iter()
        .map(|port| port.harness())
        .collect();
    let all = [
        "mhc",
        "claude_code",
        "codex",
        "opencode",
        "cursor",
        "acp",
        "custom",
    ];
    assert_eq!(ids, all);
}
