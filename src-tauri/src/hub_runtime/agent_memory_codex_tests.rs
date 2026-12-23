use ferryx_hub::sync::AgentMemoryKey;

use super::*;

const NOTE: &str = "2026-12-20T10-11-12-use-zig-cc.md";

struct Fixture {
    dir: tempfile::TempDir,
    files: Arc<Files>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex");
        let files = CodexPort::at(home, &dir.path().join("states"), "b").0;
        std::fs::create_dir_all(files.root()).unwrap();
        Self { dir, files }
    }

    fn notes(&self) -> Vec<String> {
        names_in(&self.files.notes()).unwrap()
    }

    fn read(&self, note: &str) -> String {
        std::fs::read_to_string(self.files.notes().join(note)).unwrap()
    }

    fn export(&self, cursor: &mut Option<String>) -> PortExport {
        let export = self.files.export(cursor.as_deref()).unwrap();
        *cursor = Some(export.export.cursor.clone());
        export
    }
}

fn put(dir: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), text).unwrap();
}

fn row(kind: &str, name: &str, content: &str, at: u64) -> AgentMemoryRow {
    AgentMemoryRow {
        id: AgentMemoryKey {
            identity_key: IDENTITY.into(),
            kind: kind.into(),
            key: format!("a/{name}"),
        },
        content: content.into(),
        content_sha256: sha256_hex(content),
        parent_sha256: None,
        deleted: false,
        origin_machine: "a".into(),
        hlc: format!("{at:013}.000000.a"),
        supersedes: Vec::new(),
        revision: 0,
    }
}

fn landed(holds: Option<&str>, contains: bool) -> RowOutcome {
    RowOutcome::Landed {
        holds: holds.map(sha256_hex),
        contains,
    }
}

/// Codex's rule: at most 128 bytes, a time and a slug of 1 to 80 of `[a-z0-9-]`.
fn is_codex_note(name: &str) -> bool {
    let slug = name_time(name).and_then(|_| name[20..].strip_suffix(".md"));
    name.len() <= 128
        && slug.is_some_and(|slug| {
            (1..=80).contains(&slug.len())
                && slug
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

#[test]
fn what_arrives_becomes_a_new_note_that_never_goes_out_again() {
    let b = Fixture::new();
    let root = b.files.root();
    for owned in ["MEMORY.md", "memory_summary.md", "raw_memories.md"] {
        put(&root, owned, "Codex's own");
    }
    let summary =
        "2026-12-21T01-02-03-aB9z-Fix_The_Build_and_a_very_long_title_that_goes_on_and_on.md";
    let rows = [
        row(NOTE_KIND, NOTE, "use zig cc\n", 1_766_000_000_000),
        row(
            SUMMARY_KIND,
            summary,
            "it was the linker\n",
            1_766_000_000_000,
        ),
        row(NOTE_KIND, "Odd Name.md", "odd\n", 1_766_000_000_000),
    ];

    let outcomes = b.files.apply(&rows).unwrap();

    let expected = rows.each_ref().map(|r| landed(Some(&r.content), true));
    assert_eq!(outcomes, expected);
    let notes = b.notes();
    assert_eq!(notes.len(), 3);
    assert!(notes.iter().all(|name| is_codex_note(name)), "{notes:?}");
    assert!(
        notes[0].starts_with("2025-12-17T19-33-20-odd-name-"),
        "{notes:?}"
    );
    assert!(notes[1].starts_with("2026-12-20T10-11-12-use-zig-cc-"));
    assert_eq!(b.read(&notes[1]), "use zig cc\n");
    assert_eq!(
        names_in(&root).unwrap(),
        [
            "MEMORY.md",
            "extensions",
            "memory_summary.md",
            "raw_memories.md"
        ]
    );

    let mut cursor = None;
    assert!(b.export(&mut cursor).export.rows.is_empty(), "an echo");
    // Nor when it was edited, or when the ledger is lost.
    put(&b.files.notes(), &notes[0], "odd, edited\n");
    assert!(b.export(&mut cursor).export.rows.is_empty());
    put(&b.files.notes(), &notes[0], "odd\n");
    std::fs::remove_file(b.files.state_path()).unwrap();
    assert!(b.export(&mut None).export.rows.is_empty());
    // Applied once more, nothing is written twice.
    b.files.apply(&rows).unwrap();
    assert_eq!(b.notes(), notes);
}

#[test]
fn own_notes_and_summaries_go_out_and_a_pruned_summary_deletes_nothing() {
    let b = Fixture::new();
    let summary = "thread_id: 1\nupdated_at: now\nrollout_path: /home/me/r.jsonl\ncwd: /work\ngit_branch: main\n\nrollout_path: is a field\n";
    put(&b.files.notes(), NOTE, "use zig cc\r\n");
    put(&b.files.summaries(), "2026-12-21T01-02-03-aB9z.md", summary);
    put(&b.files.root(), "MEMORY.md", "consolidated");
    let mut cursor = None;

    let rows = b.export(&mut cursor).export.rows;

    let sent: Vec<(&str, &str)> = rows
        .iter()
        .map(|row| (row.id.key.as_str(), row.content.as_str()))
        .collect();
    assert_eq!(
        sent,
        [
            ("b/2026-12-20T10-11-12-use-zig-cc.md", "use zig cc\n"),
            (
                "b/2026-12-21T01-02-03-aB9z.md",
                "updated_at: now\n\nrollout_path: is a field\n"
            ),
        ]
    );
    // This machine's own rows are not written back as notes.
    let outcomes = b.files.apply(&rows).unwrap();
    assert_eq!(outcomes[0], landed(Some("use zig cc\n"), true));
    assert_eq!(b.notes(), [NOTE]);

    std::fs::remove_dir_all(b.files.summaries()).unwrap();
    assert!(b.export(&mut cursor).export.rows.is_empty());
    put(&b.files.notes(), "2026-12-20T10-11-13-other.md", "other\n");
    b.export(&mut cursor);
    std::fs::remove_file(b.files.notes().join(NOTE)).unwrap();
    assert!(b.export(&mut cursor).export.rows.is_empty());
    let version = b.files.identities().unwrap().identities[0].version.clone();
    assert_eq!(version, None, "looked at again");
    let rows = b.export(&mut cursor).export.rows;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].deleted && rows[0].id.kind == NOTE_KIND);
}

#[test]
fn the_summary_of_a_session_that_went_on_replaces_the_older_one() {
    let b = Fixture::new();
    let summaries = b.files.summaries();
    put(
        &summaries,
        "2026-12-21T01-02-03-aB9z-first_title.md",
        "one\n",
    );
    let mut cursor = None;
    let first = b.export(&mut cursor).export.rows;
    std::fs::remove_dir_all(&summaries).unwrap();
    put(
        &summaries,
        "2026-12-21T01-02-03-aB9z-a_title.md",
        "one, two\n",
    );

    let next = b.export(&mut cursor).export.rows;

    assert_eq!(next.len(), 1);
    assert_eq!(next[0].id, first[0].id);
    assert_eq!(
        next[0].parent_sha256.as_ref(),
        Some(&first[0].content_sha256)
    );
    // Another session of the same second is another memory.
    put(&summaries, "2026-12-21T01-02-03-aB9y-a_title.md", "x\n");
    assert_ne!(b.export(&mut cursor).export.rows[0].id, first[0].id);
}

#[test]
fn a_version_that_does_not_follow_the_one_here_is_kept_as_well() {
    let b = Fixture::new();
    b.files.apply(&[row(NOTE_KIND, NOTE, "one\n", 1)]).unwrap();
    for (text, at) in [("later\n", 2), ("earlier\n", 0)] {
        let outcomes = b.files.apply(&[row(NOTE_KIND, NOTE, text, at)]).unwrap();
        assert_eq!(outcomes, [landed(Some("one\n"), false)]);
    }
    let texts: BTreeSet<String> = b.notes().iter().map(|name| b.read(name)).collect();
    assert_eq!(
        texts,
        ["earlier\n", "later\n", "one\n"].map(str::to_owned).into()
    );
    // Nor does the delete of a version that is not here remove the one that is.
    let gone = AgentMemoryRow {
        content: String::new(),
        deleted: true,
        ..row(NOTE_KIND, NOTE, "later\n", 3)
    };
    let outcomes = b.files.apply(&[gone]).unwrap();
    assert_eq!(outcomes, [landed(Some("one\n"), false)]);
    assert_eq!(b.notes().len(), 3);
}

#[test]
fn only_an_unedited_note_of_this_sync_is_replaced_or_removed() {
    let b = Fixture::new();
    let mut cursor = None;
    b.export(&mut cursor);
    let gone = |text: &str, at| AgentMemoryRow {
        content: String::new(),
        deleted: true,
        ..row(NOTE_KIND, NOTE, text, at)
    };
    b.files.apply(&[row(NOTE_KIND, NOTE, "one\n", 1)]).unwrap();
    let two = AgentMemoryRow {
        parent_sha256: Some(sha256_hex("one\n")),
        ..row(NOTE_KIND, NOTE, "two\n", 2)
    };
    b.files.apply(&[two]).unwrap();
    let notes = b.notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(b.read(&notes[0]), "two\n");

    b.files.apply(&[gone("two\n", 3)]).unwrap();
    assert!(b.notes().is_empty());
    // The deleted version stays away.
    let old = b.files.apply(&[row(NOTE_KIND, NOTE, "two\n", 2)]).unwrap();
    assert_eq!(old, [landed(None, true)]);
    assert!(b.notes().is_empty());

    b.files.apply(&[row(NOTE_KIND, NOTE, "four\n", 4)]).unwrap();
    let edited = b.notes().remove(0);
    put(&b.files.notes(), &edited, "four, and the owner's\n");
    b.files.apply(&[gone("four\n", 5)]).unwrap();
    assert_eq!(b.notes(), [edited]);

    // One the owner deleted is not written again.
    b.files
        .apply(&[
            row(NOTE_KIND, "x.md", "six\n", 6),
            row(NOTE_KIND, "y.md", "stays\n", 6),
        ])
        .unwrap();
    let written = b.notes().into_iter().find(|n| n.contains("-x-")).unwrap();
    std::fs::remove_file(b.files.notes().join(&written)).unwrap();
    for _ in 0..2 {
        assert!(b.export(&mut cursor).export.rows.is_empty());
    }
    b.files
        .apply(&[row(NOTE_KIND, "x.md", "six\n", 6)])
        .unwrap();
    assert!(!b.notes().contains(&written));
}

#[test]
fn a_note_the_owner_removed_stays_away_after_the_memory_was_cleared() {
    let b = Fixture::new();
    let mut cursor = None;
    b.export(&mut cursor);
    let rows = [
        row(NOTE_KIND, "removed.md", "removed\n", 6),
        row(NOTE_KIND, "kept.md", "kept\n", 6),
    ];
    b.files.apply(&rows).unwrap();
    b.export(&mut cursor);
    let removed = b.notes().into_iter().find(|n| n.contains("-removed-"));
    std::fs::remove_file(b.files.notes().join(removed.unwrap())).unwrap();
    for _ in 0..2 {
        b.export(&mut cursor);
    }

    std::fs::remove_dir_all(b.files.notes()).unwrap();
    assert!(b.export(&mut cursor).export.restarted);
    b.files.apply(&rows).unwrap();

    let texts: Vec<String> = b.notes().iter().map(|name| b.read(name)).collect();
    assert_eq!(texts, ["kept\n"]);
}

#[test]
fn an_own_note_edited_while_most_others_went_follows_what_it_was() {
    let b = Fixture::new();
    let others = [1, 2].map(|at| format!("2026-12-20T10-11-1{at}-other.md"));
    // First of all, so the folder is there at the first look.
    put(&b.files.notes(), "2026-12-20T10-11-10-own.md", "one\n");
    for name in &others {
        put(&b.files.notes(), name, name);
    }
    let mut cursor = None;
    b.export(&mut cursor);
    put(&b.files.notes(), "2026-12-20T10-11-10-own.md", "two\n");
    for name in &others {
        std::fs::remove_file(b.files.notes().join(name)).unwrap();
    }

    let export = b.export(&mut cursor).export;

    assert!(export.restarted);
    assert_eq!(export.rows.len(), 1);
    assert_eq!(export.rows[0].parent_sha256, Some(sha256_hex("one\n")));
}

#[test]
fn one_text_that_two_machines_have_is_here_once_until_both_delete_it() {
    let b = Fixture::new();
    let from = |machine: &str, deleted: bool, at| {
        let mut row = row(NOTE_KIND, NOTE, "same\n", at);
        row.id.key = format!("{machine}/{NOTE}");
        row.deleted = deleted;
        if deleted {
            row.content.clear();
        }
        row
    };
    b.files
        .apply(&[from("a", false, 1), from("c", false, 1)])
        .unwrap();
    assert_eq!(b.notes().len(), 1);
    b.files.apply(&[from("a", true, 2)]).unwrap();
    assert_eq!(b.notes().len(), 1);
    b.files.apply(&[from("c", true, 2)]).unwrap();
    assert!(b.notes().is_empty());
}

#[test]
fn secrets_neither_leave_nor_enter() {
    let b = Fixture::new();
    let secret = "-----BEGIN PRIVATE KEY-----\n";
    put(&b.files.notes(), NOTE, secret);
    let export = b.export(&mut None);
    assert_eq!((export.export.rows.len(), export.left_out), (0, 1));
    let outcomes = b
        .files
        .apply(&[
            row(NOTE_KIND, "k.md", secret, 1),
            row(NOTE_KIND, "empty.md", " \n", 1),
            row("skill", "s.md", "x\n", 1),
        ])
        .unwrap();
    assert_eq!(outcomes, vec![NEVER; 3]);
    assert_eq!(b.notes(), [NOTE]);
}

#[test]
fn a_codex_that_is_missing_or_keeps_no_memory_is_an_error() {
    let b = Fixture::new();
    std::fs::remove_dir(b.files.root()).unwrap();
    assert_eq!(b.files.identities().unwrap_err().code, "NO_MEMORY");
    assert!(b.files.apply(&[row(NOTE_KIND, NOTE, "x\n", 1)]).is_err());
    assert!(!b.files.root().exists(), "nothing turns it on");
    std::fs::remove_dir(&b.files.home).unwrap();
    assert_eq!(b.files.check().unwrap_err().code, "NOT_INSTALLED");
}

#[cfg(unix)]
#[test]
fn links_are_never_followed() {
    use std::os::unix::fs::symlink;
    let b = Fixture::new();
    let outside = b.dir.path().join("outside");
    put(&outside, NOTE, "outside\n");
    std::fs::create_dir_all(b.files.notes()).unwrap();
    symlink(outside.join(NOTE), b.files.notes().join(NOTE)).unwrap();
    let export = b.export(&mut None);
    assert_eq!((export.export.rows.len(), export.left_out), (0, 1));

    std::fs::remove_dir_all(b.files.root().join("extensions")).unwrap();
    symlink(&outside, b.files.root().join("extensions")).unwrap();
    let error = b
        .files
        .apply(&[row(NOTE_KIND, NOTE, "x\n", 1)])
        .unwrap_err();
    assert_eq!(error.code, "UNSUPPORTED_PATH");
    assert_eq!(names_in(&outside).unwrap(), [NOTE]);
}
