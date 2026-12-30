use std::collections::{BTreeMap, BTreeSet};

use super::agent_memory::MAX_SUPERSEDES;
use super::*;
use crate::supervisor_home::SupervisorId;

const MHC: &str = "mhc";
const PROJECT: &str = "ferryx-1a2b3c4d";

fn bot(raw: &str) -> SupervisorId {
    SupervisorId::parse(raw).unwrap()
}

fn harnesses(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// A version of file `key` written by `origin` at logical time `at`.
fn file(key: &str, content: &str, parent: Option<&str>, origin: &str, at: u32) -> AgentMemoryRow {
    AgentMemoryRow {
        id: AgentMemoryKey {
            identity_key: PROJECT.into(),
            kind: "file".into(),
            key: key.into(),
        },
        content: content.into(),
        content_sha256: sha256_hex(content),
        parent_sha256: parent.map(sha256_hex),
        deleted: false,
        origin_machine: origin.into(),
        hlc: format!("{at:013}.000000.{origin}"),
        supersedes: Vec::new(),
        revision: 0,
    }
}

fn tombstone(key: &str, content: &str, origin: &str, at: u32) -> AgentMemoryRow {
    AgentMemoryRow {
        content: String::new(),
        deleted: true,
        content_sha256: sha256_hex(content),
        ..file(key, content, Some(content), origin, at)
    }
}

/// The harness takes the row as it is.
fn taken(row: &AgentMemoryRow) -> RowOutcome {
    RowOutcome::Landed {
        holds: (!row.deleted).then(|| row.content_sha256.clone()),
        contains: true,
    }
}

/// The harness keeps `own` and puts the row beside it.
fn beside(own: &'static str) -> impl Fn(&AgentMemoryRow) -> RowOutcome {
    move |_| RowOutcome::Landed {
        holds: Some(sha256_hex(own)),
        contains: false,
    }
}

/// One machine of a group: its store and the harness-side of it.
struct Machine {
    id: &'static str,
    group: SupervisorId,
    store: MemoryStore,
    foreign: ForeignMemory,
}

impl Machine {
    async fn new(id: &'static str, group: &str) -> Self {
        Self {
            id,
            group: bot(group),
            store: MemoryStore::in_memory().await.unwrap(),
            foreign: ForeignMemory::default(),
        }
    }

    async fn export(&self, rows: Vec<AgentMemoryRow>) -> AppendReport {
        let export = AgentExport {
            cursor: "c1".into(),
            rows,
            ..AgentExport::default()
        };
        append_export(
            &self.store,
            &self.group,
            MHC,
            PROJECT,
            &export,
            &self.foreign,
        )
        .await
        .unwrap()
    }

    async fn pending(&self) -> Vec<AgentMemoryRow> {
        pending_rows(
            &self.store,
            &self.group,
            MHC,
            PROJECT,
            &self.foreign,
            usize::MAX,
            usize::MAX,
        )
        .await
        .unwrap()
    }

    /// The harness answers every waiting row with `outcome`; returns them.
    async fn hand_over(
        &self,
        outcome: impl Fn(&AgentMemoryRow) -> RowOutcome,
    ) -> Vec<AgentMemoryRow> {
        let rows = self.pending().await;
        let outcomes: Vec<_> = rows.iter().map(|row| (row.clone(), outcome(row))).collect();
        record_outcomes(&self.store, &self.group, MHC, &outcomes)
            .await
            .unwrap();
        rows
    }

    /// Every stored version of `key` as (content, deleted, conflict).
    async fn versions(&self, key: &str) -> Vec<(String, bool, bool)> {
        sqlx::query_as(
            "SELECT content, deleted, conflict FROM agent_memory
              WHERE group_id = ? AND row_key = ? ORDER BY conflict, content",
        )
        .bind(self.group.as_str())
        .bind(key)
        .fetch_all(self.store.pool())
        .await
        .unwrap()
    }

    async fn contents(&self, key: &str) -> Vec<String> {
        self.versions(key)
            .await
            .into_iter()
            .map(|(content, ..)| content)
            .collect()
    }

    async fn newest(&self) -> i64 {
        sqlx::query_scalar("SELECT COALESCE(MAX(revision), 0) FROM agent_memory")
            .fetch_one(self.store.pool())
            .await
            .unwrap()
    }
}

/// One round between machines that support `from_supports` and `to_supports`.
async fn round_with(
    from: &Machine,
    from_supports: &[&str],
    to: &Machine,
    to_supports: &[&str],
) -> (MemoryExchangeRequest, ExchangeOutcome) {
    let prepared = prepare_exchange_for(
        &from.store,
        &from.group,
        from.id,
        to.id,
        None,
        &harnesses(from_supports),
    )
    .await
    .unwrap();
    let request = prepared.request.clone();
    let answer = apply_exchange_with(&to.store, request.clone(), &harnesses(to_supports))
        .await
        .unwrap();
    let outcome = complete_exchange(&from.store, prepared, answer)
        .await
        .unwrap();
    (request, outcome)
}

/// Rounds until neither side has more.
async fn sync(from: &Machine, to: &Machine) {
    for _ in 0..20 {
        if !round_with(from, &[MHC], to, &[MHC]).await.1.more {
            return;
        }
    }
    panic!("the exchange did not settle");
}

#[tokio::test]
async fn a_version_that_names_the_stored_head_as_its_parent_replaces_it() {
    let a = Machine::new("a", "work").await;
    a.export(vec![file("notes/x.md", "one", None, "a", 1)])
        .await;
    a.export(vec![file("notes/x.md", "two", Some("one"), "a", 2)])
        .await;
    assert_eq!(
        a.versions("notes/x.md").await,
        [("two".to_owned(), false, false)]
    );

    let hub = Machine::new("hub", "work").await;
    sync(&a, &hub).await;
    a.export(vec![file("notes/x.md", "three", Some("two"), "a", 3)])
        .await;
    sync(&a, &hub).await;
    assert_eq!(
        hub.versions("notes/x.md").await,
        [("three".to_owned(), false, false)]
    );
}

#[tokio::test]
async fn concurrent_versions_are_both_kept_and_both_handed_over_until_one_joins_them() {
    let hub = Machine::new("hub", "work").await;
    let a = Machine::new("a", "work").await;
    let b = Machine::new("b", "work").await;
    a.export(vec![file("notes/x.md", "base", None, "a", 1)])
        .await;
    sync(&a, &hub).await;
    sync(&b, &hub).await;
    b.hand_over(taken).await;

    a.export(vec![file("notes/x.md", "from a", Some("base"), "a", 2)])
        .await;
    b.export(vec![file("notes/x.md", "from b", Some("base"), "b", 2)])
        .await;
    sync(&a, &hub).await;
    sync(&b, &hub).await;
    assert_eq!(
        hub.versions("notes/x.md").await,
        [
            ("from a".to_owned(), false, false),
            ("from b".to_owned(), false, true)
        ],
        "the hub keeps the head and the version written beside it"
    );
    for handed in ["from a", "from b"] {
        let rows = hub.hand_over(beside("the hub's own")).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content, handed);
    }
    assert!(hub.pending().await.is_empty());

    // B's harness merges A's version into its own; the result ends the conflict everywhere.
    let merged = |_: &AgentMemoryRow| RowOutcome::Landed {
        holds: Some(sha256_hex("both")),
        contains: true,
    };
    let theirs = b.hand_over(merged).await;
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].content, "from a");
    b.export(vec![file("notes/x.md", "both", Some("from a"), "b", 3)])
        .await;
    sync(&b, &hub).await;
    sync(&a, &hub).await;
    for machine in [&a, &b, &hub] {
        assert_eq!(machine.contents("notes/x.md").await, ["both"]);
    }
}

/// B was offline for two edits. The version it gets still replaces the one its harness holds, and
/// is handed over with that version as its parent.
#[tokio::test]
async fn an_edit_made_twice_while_a_machine_was_away_is_no_conflict_there() {
    let hub = Machine::new("hub", "work").await;
    let a = Machine::new("a", "work").await;
    let b = Machine::new("b", "work").await;
    a.export(vec![file("notes/x.md", "one", None, "a", 1)])
        .await;
    sync(&a, &hub).await;
    sync(&b, &hub).await;
    b.hand_over(taken).await;
    a.export(vec![file("notes/x.md", "two", Some("one"), "a", 2)])
        .await;
    a.export(vec![file("notes/x.md", "three", Some("two"), "a", 3)])
        .await;
    sync(&a, &hub).await;
    sync(&b, &hub).await;
    assert_eq!(b.contents("notes/x.md").await, ["three"]);
    let row = b.pending().await.remove(0);
    assert_eq!(row.parent_sha256, Some(sha256_hex("one")));
}

/// A harness that keeps both versions under two ids and the greater hash under this one settles the
/// conflict without a new version: it ends in the store too, and the next edit is handed over with
/// the version this harness really holds as its parent.
#[tokio::test]
async fn a_conflict_the_harness_settled_by_itself_ends() {
    let contents = {
        let mut both = ["from a", "from b"];
        both.sort_by_key(|text| sha256_hex(text));
        both
    };
    let greater = |_: &AgentMemoryRow| RowOutcome::Landed {
        holds: Some(sha256_hex(contents[1])),
        contains: true,
    };
    for (local, peer) in [(contents[0], contents[1]), (contents[1], contents[0])] {
        let machine = Machine::new("a", "work").await;
        machine.export(vec![file("m1", local, None, "a", 1)]).await;
        let hub = Machine::new("hub", "work").await;
        hub.export(vec![file("m1", peer, None, "hub", 1)]).await;
        sync(&machine, &hub).await;
        machine.hand_over(greater).await;
        hub.hand_over(greater).await;
        sync(&machine, &hub).await;
        for store in [&machine, &hub] {
            assert_eq!(
                store.versions("m1").await,
                [(contents[1].to_owned(), false, false)]
            );
        }
        hub.export(vec![file("m1", "next", Some(contents[1]), "hub", 2)])
            .await;
        sync(&machine, &hub).await;
        let rows = machine.pending().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].parent_sha256, Some(sha256_hex(contents[1])));
    }
}

#[tokio::test]
async fn a_late_copy_of_a_replaced_version_is_dropped() {
    let a = Machine::new("a", "work").await;
    let old = file("notes/x.md", "one", None, "a", 1);
    a.export(vec![old.clone()]).await;
    a.export(vec![file("notes/x.md", "two", Some("one"), "a", 2)])
        .await;
    assert_eq!(a.export(vec![old]).await.unchanged, 1);
    assert_eq!(a.contents("notes/x.md").await, ["two"]);

    // The same content written again later is a new version.
    a.export(vec![file("notes/x.md", "one", Some("two"), "a", 3)])
        .await;
    assert_eq!(a.contents("notes/x.md").await, ["one"]);
}

#[tokio::test]
async fn a_delete_reaches_every_machine_and_loses_to_a_concurrent_edit() {
    let hub = Machine::new("hub", "work").await;
    let a = Machine::new("a", "work").await;
    let b = Machine::new("b", "work").await;
    a.export(vec![
        file("notes/gone.md", "gone", None, "a", 1),
        file("notes/kept.md", "kept", None, "a", 1),
    ])
    .await;
    sync(&a, &hub).await;
    sync(&b, &hub).await;
    b.hand_over(taken).await;

    a.export(vec![
        tombstone("notes/gone.md", "gone", "a", 2),
        tombstone("notes/kept.md", "kept", "a", 2),
    ])
    .await;
    b.export(vec![file("notes/kept.md", "edited", Some("kept"), "b", 2)])
        .await;
    sync(&b, &hub).await;
    sync(&a, &hub).await;
    sync(&b, &hub).await;
    for machine in [&a, &b, &hub] {
        assert_eq!(
            machine.versions("notes/gone.md").await,
            [(String::new(), true, false)]
        );
        assert_eq!(
            machine.versions("notes/kept.md").await,
            [("edited".to_owned(), false, false)]
        );
    }
}

#[tokio::test]
async fn a_text_machines_had_before_they_met_is_deleted_by_any_of_them() {
    for deleter in 0..3 {
        let machines = [
            Machine::new("a", "work").await,
            Machine::new("b", "work").await,
            Machine::new("hub", "work").await,
        ];
        let [a, b, hub] = &machines;
        for (machine, at) in machines.iter().zip([1, 3, 2]) {
            machine
                .export(vec![file(NOTE, "same", None, machine.id, at)])
                .await;
        }
        let round = || async {
            for machine in [a, b, a] {
                sync(machine, hub).await;
            }
        };
        round().await;
        let newest = [a.newest().await, b.newest().await, hub.newest().await];
        round().await;
        let after = [a.newest().await, b.newest().await, hub.newest().await];
        assert_eq!(after, newest, "nothing moves any more");
        for machine in &machines {
            assert!(machine.pending().await.is_empty(), "each has it already");
        }

        let deleter = &machines[deleter];
        let gone = tombstone(NOTE, "same", deleter.id, 4);
        deleter.export(vec![gone]).await;
        round().await;
        let late = Machine::new("late", "work").await;
        sync(&late, hub).await;

        for machine in machines.iter().chain([&late]) {
            assert_eq!(
                machine.versions(NOTE).await,
                [(String::new(), true, false)],
                "{} deleted it, {}",
                deleter.id,
                machine.id
            );
        }
    }
}

/// A harness that lists what it was given again (a full export) moves nothing, and nothing goes
/// back to the machine it came from.
#[tokio::test]
async fn a_received_row_is_never_sent_back() {
    let hub = Machine::new("hub", "work").await;
    let a = Machine::new("a", "work").await;
    let b = Machine::new("b", "work").await;
    let row = file("notes/x.md", "one", None, "a", 1);
    a.export(vec![row.clone()]).await;
    sync(&a, &hub).await;
    sync(&b, &hub).await;
    b.hand_over(taken).await;

    let before = b.newest().await;
    let again = AgentMemoryRow {
        origin_machine: "b".into(),
        ..row
    };
    let report = b.export(vec![again]).await;
    assert_eq!((report.stored, report.unchanged), (0, 1));
    assert_eq!(b.newest().await, before, "no new revision");
    let (request, outcome) = round_with(&b, &[MHC], &hub, &[MHC]).await;
    assert!(request.agent_memory.unwrap().harnesses[0].rows.is_empty());
    assert_eq!(outcome.agent_applied, 0);
}

/// A peer that never answers for agent memory gets exactly the rounds it got before, and rows
/// wait for it: once it supports the harness they are sent.
#[tokio::test]
async fn a_peer_without_the_capability_receives_no_rows_until_it_has_it() {
    let hub = Machine::new("hub", "work").await;
    let a = Machine::new("a", "work").await;
    a.export(vec![file("notes/x.md", "one", None, "a", 1)])
        .await;

    let plain = prepare_exchange_for(&a.store, &a.group, "a", "hub", None, &[])
        .await
        .unwrap();
    let wire = serde_json::to_value(&plain.request).unwrap();
    assert!(wire.get("agentMemory").is_none());
    let answer = apply_exchange_with(&hub.store, plain.request, &harnesses(&[MHC]))
        .await
        .unwrap();
    let wire = serde_json::to_value(&answer).unwrap();
    assert!(wire.get("agentMemory").is_none());

    for _ in 0..2 {
        let (request, outcome) = round_with(&a, &[MHC], &hub, &[]).await;
        assert!(request.agent_memory.unwrap().harnesses[0].rows.is_empty());
        assert!(!outcome.more, "nothing left to do with this peer");
    }
    assert!(hub.versions("notes/x.md").await.is_empty());

    sync(&a, &hub).await;
    assert_eq!(hub.contents("notes/x.md").await, ["one"]);
}

#[tokio::test]
async fn rows_of_a_harness_the_peer_does_not_list_stay_here() {
    let hub = Machine::new("hub", "work").await;
    let a = Machine::new("a", "work").await;
    a.export(vec![file("notes/x.md", "one", None, "a", 1)])
        .await;
    let other = AgentExport {
        cursor: "c1".into(),
        rows: vec![file("MEMORY.md", "claude", None, "a", 1)],
        ..AgentExport::default()
    };
    append_export(
        &a.store,
        &a.group,
        "claude",
        PROJECT,
        &other,
        &ForeignMemory::default(),
    )
    .await
    .unwrap();

    for _ in 0..3 {
        let (request, _) = round_with(&a, &[MHC, "claude"], &hub, &[MHC]).await;
        let offer = request.agent_memory.unwrap();
        let claude = offer
            .harnesses
            .iter()
            .find(|push| push.harness == "claude")
            .unwrap();
        assert!(claude.rows.is_empty());
    }
    assert_eq!(hub.contents("notes/x.md").await, ["one"]);
    assert!(hub.versions("MEMORY.md").await.is_empty());
}

/// Even inside one database file, a round reads and writes only the group it names.
#[tokio::test]
async fn rows_of_one_group_are_never_paged_into_another() {
    let mut a = Machine::new("a", "work").await;
    a.export(vec![file("notes/work.md", "work", None, "a", 1)])
        .await;
    let home = Machine::new("hub", "home").await;
    a.group = bot("home");
    sync(&a, &home).await;
    assert!(home.versions("notes/work.md").await.is_empty());
    assert_eq!(home.newest().await, 0);
}

/// The machine moves from `work` to `home` and back with one harness that holds everything.
#[tokio::test]
async fn a_machine_that_switches_groups_keeps_their_memory_apart() {
    let work = Machine::new("a", "work").await;
    let shared = file("system/human.md", "work human", None, "a", 1);
    work.export(vec![shared.clone()]).await;

    // Written while the machine was in `work`, seen for the first time by the export for `home`.
    let unsent = file("notes/late.md", "work, not exported yet", None, "a", 2);
    let mut home = Machine::new("a", "home").await;
    home.foreign.add(&work.store, &home.group).await.unwrap();
    let report = home.export(vec![shared.clone(), unsent.clone()]).await;
    assert_eq!((report.stored, report.withheld), (0, 2));

    // Later edits of the same memories stay out as well; a new memory is home's.
    let edited = file("notes/late.md", "still work", Some(&unsent.content), "a", 3);
    let fresh = file("notes/home.md", "home", None, "a", 4);
    let report = home.export(vec![edited, fresh.clone()]).await;
    assert_eq!((report.stored, report.withheld), (1, 1));

    // Home's version of a memory that is work's here waits instead of being merged into it.
    let hub = Machine::new("hub", "home").await;
    hub.export(vec![file("system/human.md", "home human", None, "hub", 5)])
        .await;
    sync(&home, &hub).await;
    assert_eq!(home.contents("system/human.md").await, ["home human"]);
    assert!(home.pending().await.is_empty());
    assert!(hub.versions("notes/late.md").await.is_empty());
    assert_eq!(hub.contents("notes/home.md").await, ["home"]);

    // Back in `work`: home's memories, sent or not, stay out and work's own go on.
    let mut back = Machine {
        foreign: ForeignMemory::default(),
        ..work
    };
    back.foreign.add(&home.store, &back.group).await.unwrap();
    let report = back
        .export(vec![
            file("system/human.md", "work human 2", None, "a", 6),
            fresh,
            file("notes/home-unsent.md", "home, unsent", None, "a", 7),
        ])
        .await;
    assert_eq!((report.stored, report.withheld), (1, 2));
    assert_eq!(back.contents("system/human.md").await, ["work human 2"]);
    assert!(back.versions("notes/home.md").await.is_empty());
}

#[tokio::test]
async fn secrets_oversized_and_forged_rows_are_refused_from_both_sides() {
    let secret = file("notes/s.md", "api_key = abcdef", None, "a", 1);
    let large = file(
        "notes/l.md",
        &"x".repeat(AGENT_ROW_MAX_BYTES + 1),
        None,
        "a",
        1,
    );
    let forged = AgentMemoryRow {
        content: "not what the hash says".into(),
        ..file("notes/f.md", "original", None, "a", 1)
    };
    let a = Machine::new("a", "work").await;
    let rows = vec![secret, large, forged];
    assert_eq!(a.export(rows.clone()).await.refused, 3);

    let answer = apply_exchange_with(
        &a.store,
        MemoryExchangeRequest {
            from_machine_id: "peer".into(),
            pushed: Vec::new(),
            pull_since: 0,
            limit: None,
            supervisor_id: Some("work".into()),
            agent_memory: Some(AgentMemoryOffer {
                harnesses: vec![AgentMemoryPush {
                    harness: MHC.into(),
                    pull_since: 0,
                    rows,
                }],
            }),
        },
        &harnesses(&[MHC]),
    )
    .await
    .unwrap();
    assert_eq!(answer.agent_memory.unwrap().applied(), 0);
    assert_eq!(a.newest().await, 0);
}

/// Large rows are spread over pages that never pass the byte bound, together with supervisor rows.
#[tokio::test]
async fn pages_with_large_agent_rows_stay_within_the_exchange_bound() {
    let hub = Machine::new("hub", "work").await;
    let a = Machine::new("a", "work").await;
    let rows: Vec<_> = (0..12)
        .map(|n| {
            let content = format!("{n}{}", "y\n".repeat(100 * 1024));
            file(&format!("notes/{n}.md"), &content, None, "a", n)
        })
        .collect();
    a.export(rows).await;
    for n in 0..10 {
        put_memory(
            &a.store,
            MemoryWriteInput {
                memory_id: Some(format!("m{n}")),
                scope: MemoryScope::AllProjects,
                project_binding: None,
                thread_id: None,
                content: "z".repeat(MEMORY_CONTENT_MAX_BYTES),
                origin_host_id: "a".into(),
                edited_by_user: false,
            },
        )
        .await
        .unwrap();
    }
    let mut pages = 0;
    loop {
        let (request, outcome) = round_with(&a, &[MHC], &hub, &[MHC]).await;
        assert!(serde_json::to_vec(&request).unwrap().len() < EXCHANGE_BODY_MAX * 6 / 10);
        pages += 1;
        if !outcome.more {
            break;
        }
        assert!(pages < 20, "the exchange did not settle");
    }
    assert_eq!(hub.newest().await, 12);
    assert!(pages > 3);
}

/// A peer whose store was replaced gets everything again, rows that came from it included.
#[tokio::test]
async fn a_replaced_store_is_filled_again() {
    let hub = Machine::new("hub", "work").await;
    let a = Machine::new("a", "work").await;
    hub.export(vec![file("notes/hub.md", "hub", None, "hub", 1)])
        .await;
    a.export(vec![file("notes/a.md", "a", None, "a", 1)]).await;
    sync(&a, &hub).await;

    let empty = Machine::new("hub", "work").await;
    sync(&a, &empty).await;
    assert_eq!(empty.contents("notes/hub.md").await, ["hub"]);
    assert_eq!(empty.contents("notes/a.md").await, ["a"]);
}

#[test]
fn a_row_never_prints_its_content() {
    let row = file("notes/x.md", "private words", None, "a", 1);
    assert!(!format!("{row:?}").contains("private"));
}

/// A machine whose harness keeps files the way mhc does: a row replaces the file only when it
/// names the file's text as its parent, everything else is put beside it.
struct Files {
    machine: Machine,
    text: BTreeMap<String, String>,
    /// What the last export or taken row left at each file: its hash, `None` for a deleted one.
    synced: BTreeMap<String, Option<String>>,
    /// Versions kept beside a file.
    copies: Vec<AgentMemoryRow>,
    settled: BTreeMap<String, Vec<Ancestor>>,
    /// Files whose copies the owner removed since the last export.
    answered: BTreeSet<String>,
    /// An edit is open that was not committed: nothing may replace the file.
    draft: bool,
    /// Every version it exported or was given (content, tombstone), with its latest time.
    seen: BTreeMap<(String, String, bool), String>,
    clock: u32,
}

const NOTE: &str = "notes/x.md";

impl Files {
    async fn new(id: &'static str) -> Self {
        Self {
            machine: Machine::new(id, "work").await,
            text: BTreeMap::new(),
            synced: BTreeMap::new(),
            copies: Vec::new(),
            settled: BTreeMap::new(),
            answered: BTreeSet::new(),
            draft: false,
            seen: BTreeMap::new(),
            clock: 0,
        }
    }

    fn write(&mut self, text: Option<&str>) {
        match text {
            Some(text) => self.text.insert(NOTE.into(), text.into()),
            None => self.text.remove(NOTE),
        };
    }

    /// The owner writes `text` from both versions and removes the copies.
    fn resolve(&mut self, text: &str) {
        self.write(Some(text));
        self.remove_copies();
    }

    /// The owner removes the copies; the file stays as it is.
    fn remove_copies(&mut self) {
        for copy in self.copies.drain(..) {
            self.answered.insert(copy.id.key.clone());
            self.settled
                .entry(copy.id.key.clone())
                .or_default()
                .push(copy.version());
        }
    }

    fn note(&self) -> Option<&str> {
        self.text.get(NOTE).map(String::as_str)
    }

    async fn export(&mut self) {
        let mut rows = Vec::new();
        let keys: BTreeSet<String> = self
            .text
            .keys()
            .chain(self.synced.keys())
            .cloned()
            .collect();
        for key in keys {
            let now = self.text.get(&key).map(|text| sha256_hex(text));
            let before = self.synced.get(&key).cloned();
            if before.as_ref() == Some(&now) && !self.answered.remove(&key) {
                continue;
            }
            self.clock += 1;
            let before = before.flatten();
            let mut row = file(&key, "", None, self.machine.id, self.clock);
            row.parent_sha256 = before.clone().filter(|_| before != now);
            row.supersedes = self.settled.get(&key).cloned().unwrap_or_default();
            match self.text.get(&key) {
                Some(text) => {
                    row.content.clone_from(text);
                    row.content_sha256 = sha256_hex(text);
                }
                None => {
                    row.deleted = true;
                    row.content_sha256 = before.unwrap();
                }
            }
            self.synced.insert(key, now);
            self.see(&row);
            rows.push(row);
        }
        self.machine.export(rows).await;
    }

    /// Notes the version; returns whether it knew it.
    fn see(&mut self, row: &AgentMemoryRow) -> bool {
        let version = (row.id.key.clone(), row.content_sha256.clone(), row.deleted);
        let at = self.seen.entry(version).or_default();
        let known = *at >= row.hlc;
        if !known {
            at.clone_from(&row.hlc);
        }
        known
    }

    fn apply(&mut self, row: &AgentMemoryRow) -> RowOutcome {
        self.clock = self.clock.max(row.hlc[..13].parse().unwrap());
        if !row.deleted {
            self.copies.retain(|copy| {
                copy.version().names(&row.version())
                    || !row.supersedes.iter().any(|old| old.names(&copy.version()))
            });
        }
        let key = &row.id.key;
        let held = self.text.get(key).map(|text| sha256_hex(text));
        // A version it knows is passed over, unless it replaces what is here or was kept beside a
        // file that is gone.
        let returns = held.is_none()
            && !row.deleted
            && self
                .copies
                .iter()
                .any(|copy| copy.version().names(&row.version()));
        let follows = !self.draft && held.is_some() && held == row.parent_sha256;
        if self.see(row) && !returns && !follows {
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
            if held.as_ref() == Some(&row.content_sha256) {
                self.text.remove(key);
            }
            !self.text.contains_key(key)
        } else if held.is_none() || follows {
            self.text.insert(key.clone(), row.content.clone());
            self.copies.retain(|copy| copy.content != row.content);
            true
        } else {
            held.as_ref() == Some(&row.content_sha256)
        };
        let holds = self.text.get(key).map(|text| sha256_hex(text));
        if contains {
            self.synced.insert(key.clone(), holds.clone());
        } else if !row.deleted {
            self.copies.push(row.clone());
        }
        RowOutcome::Landed { holds, contains }
    }

    /// What the driver does, then one exchange with the hub, then what arrived.
    async fn step(&mut self, hub: &Machine) {
        for exchange in [true, false] {
            self.export().await;
            loop {
                let rows = self.machine.pending().await;
                if rows.is_empty() {
                    break;
                }
                let outcomes: Vec<_> = rows
                    .into_iter()
                    .map(|row| {
                        let outcome = self.apply(&row);
                        (row, outcome)
                    })
                    .collect();
                record_outcomes(&self.machine.store, &self.machine.group, MHC, &outcomes)
                    .await
                    .unwrap();
            }
            if exchange {
                sync(&self.machine, hub).await;
            }
        }
    }
}

async fn settle(hub: &Machine, machines: &mut [&mut Files]) {
    for _ in 0..3 {
        for machine in machines.iter_mut() {
            machine.step(hub).await;
        }
    }
}

async fn conflicts(machine: &Machine) -> i64 {
    summary(&machine.store, &machine.group).await.unwrap()[0].conflicts
}

#[tokio::test]
async fn a_revert_and_a_recreated_file_reach_every_machine() {
    let hub = Machine::new("hub", "work").await;
    let (mut a, mut b) = (Files::new("a").await, Files::new("b").await);
    for text in [
        Some("one"),
        Some("two"),
        Some("one"),
        None,
        Some("one"),
        Some("three"),
    ] {
        a.write(text);
        settle(&hub, &mut [&mut a, &mut b]).await;
        assert_eq!(b.note(), text);
        assert_eq!(conflicts(&hub).await, 0);
    }
    // And back, from the machine that only received them.
    b.write(Some("one"));
    settle(&hub, &mut [&mut a, &mut b]).await;
    assert_eq!(a.note(), Some("one"));
    assert!(a.copies.is_empty() && b.copies.is_empty());
}

/// Every machine starts with the same seed text; one has written in it since.
#[tokio::test]
async fn a_machine_that_joins_with_the_seed_text_blocks_and_hides_nothing() {
    let hub = Machine::new("hub", "work").await;
    let (mut a, mut b) = (Files::new("a").await, Files::new("b").await);
    a.write(Some("seed"));
    settle(&hub, &mut [&mut a]).await;
    a.write(Some("the owner"));
    settle(&hub, &mut [&mut a]).await;

    // Its seed is newer by the clock.
    b.clock = 100;
    b.write(Some("seed"));
    settle(&hub, &mut [&mut b, &mut a]).await;
    assert_eq!(b.note(), Some("the owner"));

    b.write(Some("the owner, more"));
    settle(&hub, &mut [&mut b, &mut a]).await;
    assert_eq!(a.note(), Some("the owner, more"));
    a.write(Some("the owner, and more"));
    settle(&hub, &mut [&mut a, &mut b]).await;
    assert_eq!(b.note(), Some("the owner, and more"));
    assert_eq!(hub.contents(NOTE).await, ["the owner, and more"]);
}

/// A and B hold a version each, with the other's beside it.
async fn conflicted() -> (Machine, Files, Files) {
    let hub = Machine::new("hub", "work").await;
    let (mut a, mut b) = (Files::new("a").await, Files::new("b").await);
    a.write(Some("base"));
    settle(&hub, &mut [&mut a, &mut b]).await;
    a.write(Some("from a"));
    b.write(Some("from b"));
    a.export().await;
    b.export().await;
    settle(&hub, &mut [&mut a, &mut b]).await;
    assert_eq!((a.note(), b.note()), (Some("from a"), Some("from b")));
    (hub, a, b)
}

#[tokio::test]
async fn an_edit_on_one_side_of_a_conflict_replaces_only_its_own_version() {
    let (hub, mut a, mut b) = conflicted().await;
    a.write(Some("from a, again"));
    settle(&hub, &mut [&mut a, &mut b]).await;

    assert_eq!(b.note(), Some("from b"));
    let beside: Vec<&str> = b.copies.iter().map(|copy| copy.content.as_str()).collect();
    assert_eq!(beside, ["from a, again"], "the older one is out of date");
    for store in [&hub, &a.machine, &b.machine] {
        let mut contents = store.contents(NOTE).await;
        contents.sort();
        assert_eq!(contents, ["from a, again", "from b"]);
        assert_eq!(conflicts(store).await, 1, "the owner can see it");
    }

    // Until one machine resolves it.
    a.resolve("both");
    settle(&hub, &mut [&mut a, &mut b]).await;
    assert_eq!(b.note(), Some("both"));
    assert_eq!(hub.contents(NOTE).await, ["both"]);
    assert_eq!(conflicts(&a.machine).await, 0);
}

/// Nothing moves any more, however often the machines talk.
async fn assert_at_rest(hub: &Machine, machines: &mut [&mut Files]) {
    let before = hub.newest().await;
    settle(hub, machines).await;
    assert_eq!(hub.newest().await, before, "rows go round");
}

#[tokio::test]
async fn keeping_the_own_version_of_a_conflict_reaches_every_machine() {
    let (hub, mut a, mut b) = conflicted().await;
    let mut c = Files::new("c").await;
    settle(&hub, &mut [&mut c, &mut a, &mut b]).await;

    // B's text is the one that is kept, then A's in another conflict.
    b.remove_copies();
    settle(&hub, &mut [&mut a, &mut b, &mut c]).await;
    for machine in [&a, &b, &c] {
        assert_eq!(machine.note(), Some("from b"));
        assert!(machine.copies.is_empty());
        assert_eq!(conflicts(&machine.machine).await, 0);
    }
    assert_eq!(hub.contents(NOTE).await, ["from b"]);
    assert_at_rest(&hub, &mut [&mut a, &mut b, &mut c]).await;
}

/// The owner keeps what was committed: that is newer than the version kept beside it.
#[tokio::test]
async fn dropping_an_open_edit_and_the_copy_beside_it_leaves_no_machine_apart() {
    let hub = Machine::new("hub", "work").await;
    let (mut a, mut b) = (Files::new("a").await, Files::new("b").await);
    a.write(Some("base"));
    settle(&hub, &mut [&mut a, &mut b]).await;
    b.draft = true;
    a.write(Some("from a"));
    settle(&hub, &mut [&mut a, &mut b]).await;
    assert_eq!((b.note(), b.copies.len()), (Some("base"), 1));

    b.draft = false;
    b.remove_copies();
    settle(&hub, &mut [&mut a, &mut b]).await;

    assert_eq!((a.note(), b.note()), (Some("base"), Some("base")));
    assert_eq!(hub.contents(NOTE).await, ["base"]);
    assert_at_rest(&hub, &mut [&mut a, &mut b]).await;
}

/// The hub's own harness holds one side, too.
#[tokio::test]
async fn a_version_that_outlives_a_delete_comes_back_to_who_had_it_beside() {
    let (hub, mut a, mut b) = conflicted().await;
    let mut c = Files::new("c").await;
    settle(&hub, &mut [&mut c, &mut a, &mut b]).await;
    let left = c.note().unwrap().to_owned();
    assert_eq!(c.copies.len(), 1);
    let mut on_hub = Files {
        machine: hub,
        ..Files::new("hub").await
    };
    for _ in 0..2 {
        for row in on_hub.machine.pending().await {
            let outcome = on_hub.apply(&row);
            let group = &on_hub.machine.group;
            record_outcomes(&on_hub.machine.store, group, MHC, &[(row, outcome)])
                .await
                .unwrap();
        }
    }
    let on_the_hub = on_hub.note().unwrap().to_owned();

    // Whoever holds what the hub holds deletes it.
    let other = if on_the_hub == "from a" {
        a.write(None);
        "from b"
    } else {
        b.write(None);
        "from a"
    };
    settle(&on_hub.machine, &mut [&mut a, &mut b, &mut c]).await;
    for row in on_hub.machine.pending().await {
        on_hub.apply(&row);
    }

    assert_eq!(on_hub.note(), Some(other), "c had {left}");
    for machine in [&a, &b, &c] {
        assert_eq!(machine.note(), Some(other));
    }
    assert_at_rest(&on_hub.machine, &mut [&mut a, &mut b, &mut c]).await;
}

#[tokio::test]
async fn a_batch_ends_at_its_row_limit_and_a_permanent_refusal_waits_for_a_restart() {
    let hub = Machine::new("hub", "work").await;
    let rows = (0..3).map(|n| file(&format!("notes/{n}.md"), "x", None, "a", n + 1));
    let peer = Machine::new("a", "work").await;
    peer.export(rows.collect()).await;
    sync(&peer, &hub).await;
    let batch = |max_rows| {
        pending_rows(
            &hub.store,
            &hub.group,
            MHC,
            PROJECT,
            &hub.foreign,
            max_rows,
            usize::MAX,
        )
    };
    assert_eq!(batch(2).await.unwrap().len(), 2);
    assert_eq!(batch(0).await.unwrap().len(), 1, "one always goes");

    hub.hand_over(|_| RowOutcome::Refused { permanent: true })
        .await;
    retry_refused(&hub.store, &hub.group, MHC, false)
        .await
        .unwrap();
    assert!(hub.pending().await.is_empty());
    let shown = summary(&hub.store, &hub.group).await.unwrap();
    assert_eq!(shown[0].refused, 3, "the owner can see it");
    retry_refused(&hub.store, &hub.group, MHC, true)
        .await
        .unwrap();
    assert_eq!(hub.pending().await.len(), 3);
}

#[tokio::test]
async fn a_delete_on_one_side_of_a_conflict_removes_only_its_own_version() {
    let (hub, mut a, mut b) = conflicted().await;
    a.write(None);
    settle(&hub, &mut [&mut a, &mut b]).await;

    assert_eq!(b.note(), Some("from b"));
    assert_eq!(a.note(), Some("from b"), "the version that is left");
    assert!(b.copies.is_empty(), "nothing is left to resolve");
    let mut later = Files::new("c").await;
    settle(&hub, &mut [&mut later]).await;
    assert_eq!(later.note(), Some("from b"));
    assert_eq!(
        hub.versions(NOTE).await,
        [("from b".to_owned(), false, false)]
    );
}

/// B was away for more edits than a row names ancestors, then edits what it still has.
#[tokio::test]
async fn an_edit_older_than_the_lineage_replaces_nothing() {
    let hub = Machine::new("hub", "work").await;
    let (mut a, mut b) = (Files::new("a").await, Files::new("b").await);
    a.write(Some("version 0"));
    settle(&hub, &mut [&mut a, &mut b]).await;
    let last = format!("version {}", MAX_SUPERSEDES + 5);
    for n in 1..=MAX_SUPERSEDES + 5 {
        a.write(Some(&format!("version {n}")));
        a.export().await;
    }
    b.write(Some("an edit of version 0"));
    settle(&hub, &mut [&mut b, &mut a]).await;

    assert_eq!(a.note(), Some(last.as_str()));
    let contents = hub.contents(NOTE).await;
    assert!(contents.contains(&last), "{contents:?}");
    assert!(contents.contains(&"an edit of version 0".to_owned()));
}

/// mhc copies a project's old, path-keyed store into the one keyed by its remote. The copy is a new
/// identity, but its memory is still the old group's.
#[tokio::test]
async fn memory_taken_over_from_another_identity_stays_in_the_group_it_was_in() {
    let old = AgentMemoryKey {
        identity_key: "path-1".into(),
        kind: "file".into(),
        key: NOTE.into(),
    };
    let row_of = |identity: &str, key: &str, at: u32| {
        let mut row = file(key, key, None, "a", at);
        row.id.identity_key = identity.into();
        row
    };
    let export = async |machine: &Machine, identity: &str, rows: Vec<AgentMemoryRow>| {
        let shared_with = rows
            .iter()
            .filter(|_| identity != "path-1")
            .map(|row| (row.id.clone(), vec!["path-1".to_owned()]))
            .collect();
        let export = AgentExport {
            cursor: "c".into(),
            rows,
            shared_with,
            ..AgentExport::default()
        };
        append_export(
            &machine.store,
            &machine.group,
            MHC,
            identity,
            &export,
            &machine.foreign,
        )
        .await
        .unwrap()
    };
    let default = Machine::new("a", "default").await;
    export(&default, "path-1", vec![row_of("path-1", NOTE, 1)]).await;

    let mut work = Machine::new("a", "work").await;
    work.foreign.add(&default.store, &work.group).await.unwrap();
    // The adoption also brought a file nobody exported in the old group.
    let adopted = ["notes/late.md", NOTE].map(|key| row_of("remote-1", key, 2));
    let report = export(&work, "remote-1", adopted.to_vec()).await;
    assert_eq!((report.stored, report.withheld), (0, 2));
    assert_eq!(work.newest().await, 0);
    let shown = summary(&work.store, &work.group).await.unwrap();
    assert_eq!(shown[0].withheld, 2, "the owner can see it");

    // Once the old store was looked at in this group too, what is new in it is this group's.
    let late = vec![
        row_of("path-1", NOTE, 1),
        row_of("path-1", "notes/late.md", 2),
    ];
    export(&work, "path-1", late).await;
    let report = export(
        &work,
        "remote-1",
        vec![row_of("remote-1", "notes/new.md", 3), adopted[1].clone()],
    )
    .await;
    assert_eq!((report.stored, report.withheld), (1, 1));

    // A peer's version of a withheld memory is not merged into the old group's text either.
    let hub = Machine::new("hub", "work").await;
    export(&hub, "remote-1", vec![row_of("remote-1", NOTE, 9)]).await;
    sync(&work, &hub).await;
    let pending = pending_rows(
        &work.store,
        &work.group,
        MHC,
        "remote-1",
        &work.foreign,
        usize::MAX,
        usize::MAX,
    );
    assert!(pending.await.unwrap().is_empty());
    assert!(!work.foreign.names(MHC, &adopted[0].id));
    assert!(work.foreign.names(MHC, &old));
}

/// Exports `rows` as all a harness has after its view started over.
async fn start_over(machine: &Machine, rows: Vec<AgentMemoryRow>) {
    let export = AgentExport {
        cursor: "c2".into(),
        rows,
        restarted: true,
        ..AgentExport::default()
    };
    append_export(
        &machine.store,
        &machine.group,
        MHC,
        PROJECT,
        &export,
        &machine.foreign,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_text_exported_after_a_start_over_is_no_successor_of_what_was_held() {
    let a = Machine::new("a", "work").await;
    a.export(vec![file(NOTE, "one", None, "a", 1)]).await;

    start_over(&a, vec![file(NOTE, "unrelated", None, "a", 2)]).await;

    assert_eq!(a.contents(NOTE).await, ["one", "unrelated"]);
    let offered = a.pending().await;
    assert_eq!(offered.len(), 1);
    assert_eq!(offered[0].content, "one");
    assert_eq!(
        offered[0].parent_sha256, None,
        "it must not replace the text"
    );
}

#[tokio::test]
async fn a_start_over_brings_back_what_is_missing_and_updates_an_earlier_state() {
    let a = Machine::new("a", "work").await;
    a.export(vec![
        file(NOTE, "one", None, "a", 1),
        file("notes/y.md", "y", None, "a", 1),
    ])
    .await;
    a.export(vec![file(NOTE, "two", Some("one"), "a", 2)]).await;

    // An old copy of the memory, without one file.
    start_over(&a, vec![file(NOTE, "one", None, "a", 3)]).await;

    assert_eq!(a.contents(NOTE).await, ["two"]);
    let offered: BTreeMap<String, Option<String>> = a
        .pending()
        .await
        .into_iter()
        .map(|row| (row.content, row.parent_sha256))
        .collect();
    let expected = [
        ("two".to_owned(), Some(sha256_hex("one"))),
        ("y".to_owned(), None),
    ];
    assert_eq!(offered, expected.into());
}

#[tokio::test]
async fn a_start_over_does_not_let_the_memory_into_another_group() {
    let work = Machine::new("a", "work").await;
    work.export(vec![file(NOTE, "one", None, "a", 1)]).await;
    start_over(&work, Vec::new()).await;
    let mut other = Machine::new("a", "default").await;
    other.foreign.add(&work.store, &other.group).await.unwrap();

    let report = other.export(vec![file(NOTE, "one", None, "a", 2)]).await;

    assert_eq!((report.stored, report.withheld), (0, 1));
}

async fn explain_memory_plan(store: &MemoryStore, sql: &str) -> Vec<String> {
    sqlx::query_as::<_, (i64, i64, i64, String)>(&format!("EXPLAIN QUERY PLAN {sql}"))
        .fetch_all(store.pool())
        .await
        .unwrap()
        .into_iter()
        .map(|(_, _, _, detail)| detail)
        .collect()
}

#[tokio::test]
async fn agent_memory_queries_use_partial_and_covering_indexes() {
    let store = MemoryStore::in_memory().await.unwrap();

    let pending_plan = explain_memory_plan(
        &store,
        "SELECT kind, row_key, revision FROM agent_memory
          WHERE group_id = 'work' AND harness = 'mhc' AND identity_key = 'proj-1'
            AND local_state = 'pending'
          ORDER BY revision ASC",
    )
    .await;
    assert!(
        pending_plan
            .iter()
            .any(|d| d.contains("COVERING INDEX idx_agent_memory_pending")),
        "pending_rows should use partial covering index: {pending_plan:?}"
    );
    assert!(
        pending_plan.iter().all(|d| !d.contains("TEMP B-TREE")),
        "pending_rows should not sort with temp B-tree: {pending_plan:?}"
    );

    let refused_plan = explain_memory_plan(
        &store,
        "UPDATE agent_memory SET local_state = 'pending'
          WHERE group_id = 'work' AND harness = 'mhc'
            AND local_state IN ('refused', 'declined')
            AND local_state = 'refused'",
    )
    .await;
    assert!(
        refused_plan
            .iter()
            .any(|d| d.contains("idx_agent_memory_refused")),
        "retry_refused(permanent=false) should use partial refused index: {refused_plan:?}"
    );

    let declined_plan = explain_memory_plan(
        &store,
        "UPDATE agent_memory SET local_state = 'pending'
          WHERE group_id = 'work' AND harness = 'mhc'
            AND local_state IN ('refused', 'declined')",
    )
    .await;
    assert!(
        declined_plan
            .iter()
            .any(|d| d.contains("idx_agent_memory_refused")),
        "retry_refused(permanent=true) should use partial refused index: {declined_plan:?}"
    );

    let summary_plan = explain_memory_plan(
        &store,
        "SELECT harness, identity_key,
                SUM(conflict = 0 AND deleted = 0) AS memories,
                SUM(conflict) AS conflicts,
                SUM(local_state = 'pending') AS pending,
                SUM(local_state IN ('refused', 'declined')) AS refused,
                0 AS withheld
           FROM agent_memory WHERE group_id = 'work' GROUP BY harness, identity_key",
    )
    .await;
    assert!(
        summary_plan
            .iter()
            .any(|d| d.contains("COVERING INDEX idx_agent_memory_summary_cover")),
        "summary should use covering index without touching content pages: {summary_plan:?}"
    );
}

#[tokio::test]
async fn retry_refused_respects_permanent_flag_with_partial_index() {
    let a = Machine::new("a", "work").await;
    let b = Machine::new("b", "work").await;
    b.export(vec![
        file("notes/temp.md", "temp", None, "b", 1),
        file("notes/perm.md", "perm", None, "b", 2),
    ])
    .await;
    sync(&a, &b).await;

    let offered = a.pending().await;
    assert_eq!(offered.len(), 2);
    record_outcomes(
        &a.store,
        &a.group,
        MHC,
        &[
            (offered[0].clone(), RowOutcome::Refused { permanent: false }),
            (offered[1].clone(), RowOutcome::Refused { permanent: true }),
        ],
    )
    .await
    .unwrap();
    assert!(a.pending().await.is_empty());

    retry_refused(&a.store, &a.group, MHC, false).await.unwrap();
    let after_transient = a.pending().await;
    assert_eq!(after_transient.len(), 1);
    assert_eq!(after_transient[0].id.key, offered[0].id.key);

    retry_refused(&a.store, &a.group, MHC, true).await.unwrap();
    let after_permanent = a.pending().await;
    assert_eq!(after_permanent.len(), 2);
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_10wh_agent_memory_pending_refused_summary_30k() {
    let store = MemoryStore::in_memory().await.unwrap();
    let group = bot("work");
    let foreign = ForeignMemory::default();
    let payload = "x".repeat(4_500);
    let payload_sha = sha256_hex(&payload);

    let mut tx = store.pool().begin().await.unwrap();
    for i in 0..30_000usize {
        let identity = format!("ident-{}", i % 163);
        let row_key = format!("notes/{i:05}.md");
        let state = if i < 12 {
            "pending"
        } else if i < 16 {
            "refused"
        } else if i < 20 {
            "declined"
        } else {
            "offered"
        };
        sqlx::query(
            "INSERT INTO agent_memory
                (group_id, harness, identity_key, kind, row_key, content_sha256, deleted,
                 content, parent_sha256, supersedes, origin_machine, hlc, conflict,
                 local_state, revision, received_from)
             VALUES (?, ?, ?, 'file', ?, ?, 0, ?, NULL, '[]', 'm1', ?, 0, ?, ?, NULL)",
        )
        .bind(group.as_str())
        .bind(MHC)
        .bind(&identity)
        .bind(&row_key)
        .bind(&payload_sha)
        .bind(&payload)
        .bind(format!("{i:013}.000000.m1"))
        .bind(state)
        .bind(i64::try_from(i + 1).unwrap())
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();

    let t0 = std::time::Instant::now();
    let mut pending_total = 0usize;
    for i in 0..163usize {
        let rows = pending_rows(
            &store,
            &group,
            MHC,
            &format!("ident-{i}"),
            &foreign,
            100,
            1024 * 1024,
        )
        .await
        .unwrap();
        pending_total += rows.len();
    }
    let pending_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t1 = std::time::Instant::now();
    retry_refused(&store, &group, MHC, false).await.unwrap();
    let retry_ms = t1.elapsed().as_secs_f64() * 1000.0;

    let t2 = std::time::Instant::now();
    let sums = summary(&store, &group).await.unwrap();
    let summary_ms = t2.elapsed().as_secs_f64() * 1000.0;

    eprintln!(
        "10WH_BENCH ferryx-hub-sync agent_memory_30k pending_x163_ms={pending_ms:.3} pending_total={pending_total} retry_refused_ms={retry_ms:.3} summary_ms={summary_ms:.3} identities={}",
        sums.len()
    );
}
