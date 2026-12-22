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
        )
        .await
        .unwrap()
    }

    /// The harness takes every waiting row with `outcome`; returns them.
    async fn hand_over(&self, outcome: RowOutcome) -> Vec<AgentMemoryRow> {
        let rows = self.pending().await;
        let outcomes: Vec<_> = rows.iter().map(|row| (row.clone(), outcome)).collect();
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
    b.hand_over(RowOutcome::Held).await;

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
        let rows = hub.hand_over(RowOutcome::Kept).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content, handed);
    }
    assert!(hub.pending().await.is_empty());

    // B's harness merges A's version into its own; the result ends the conflict everywhere.
    let theirs = b.hand_over(RowOutcome::Kept).await;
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
    b.hand_over(RowOutcome::Held).await;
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

/// After "both kept, the greater hash is the content", the next edit is handed over with the
/// version this harness really holds as its parent.
#[tokio::test]
async fn the_greater_hash_is_held_when_the_harness_says_so() {
    let contents = {
        let mut both = ["from a", "from b"];
        both.sort_by_key(|text| sha256_hex(text));
        both
    };
    for (local, peer) in [(contents[0], contents[1]), (contents[1], contents[0])] {
        let machine = Machine::new("a", "work").await;
        machine
            .export(vec![file("m1", local, None, "a", 1)])
            .await;
        let hub = Machine::new("hub", "work").await;
        hub.export(vec![file("m1", peer, None, "hub", 1)]).await;
        sync(&machine, &hub).await;
        machine.hand_over(RowOutcome::GreaterHashHeld).await;
        hub.hand_over(RowOutcome::GreaterHashHeld).await;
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
    b.hand_over(RowOutcome::Held).await;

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
    b.hand_over(RowOutcome::Held).await;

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
