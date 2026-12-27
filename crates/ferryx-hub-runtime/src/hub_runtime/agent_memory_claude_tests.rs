use ferryx_hub::sync::{AgentMemoryKey, Ancestor};

use super::*;

const PROJECT: &str = "ferryx-787dc34f";
const TOPIC: &str = "deploy.md";

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A clone of this project in `<base>/<name>` with one Claude Code session in it; returns the
/// memory folder it has under `config`.
pub(in crate::hub_runtime) fn clone_with_session(
    config: &Path,
    base: &Path,
    name: &str,
) -> PathBuf {
    let root = base.canonicalize().unwrap().join(name);
    write(
        &root.join(".git/config"),
        "[remote \"origin\"]\n\turl = https://github.com/Indosaram/ferryx.git\n",
    );
    let folder =
        folder_name(&root).unwrap_or_else(|| format!("folder-of-{}", name.replace('/', "-")));
    session(config, &folder, &root);
    config.join("projects").join(folder).join("memory")
}

fn session(config: &Path, folder: &str, cwd: &Path) {
    let line = serde_json::json!({"type": "user", "cwd": cwd});
    write(
        &config.join("projects").join(folder).join("s.jsonl"),
        &format!("{{\"type\":\"summary\"}}\n{line}\n"),
    );
}

struct Fixture {
    dir: tempfile::TempDir,
    files: Arc<Files>,
    memory: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("claude");
        let memory = clone_with_session(&config, dir.path(), "main");
        let files = ClaudePort::at(config, false, &dir.path().join("states"), "b").0;
        Self { dir, files, memory }
    }

    fn write(&self, name: &str, text: &str) {
        write(&self.memory.join(name), text);
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.memory.join(name)).ok()
    }

    fn names(&self) -> Vec<String> {
        names_in(&self.memory).unwrap()
    }

    fn list(&self) -> PortIdentities {
        self.files.identities().unwrap()
    }

    /// Everything that is new since `cursor`.
    fn export(&self, cursor: &mut Option<String>) -> PortExport {
        assert_eq!(self.list().identities.len(), 1);
        let export = self.files.export(PROJECT, cursor.as_deref()).unwrap();
        *cursor = Some(export.export.cursor.clone());
        export
    }

    /// What goes out once a missing file was missed twice.
    fn exports_after_two_looks(&self, cursor: &mut Option<String>) -> Vec<AgentMemoryRow> {
        assert!(self.export(cursor).export.rows.is_empty());
        assert_eq!(self.list().identities[0].version, None, "looked at again");
        self.export(cursor).export.rows
    }

    fn apply(&self, rows: &[AgentMemoryRow]) -> Vec<RowOutcome> {
        self.list();
        self.files.apply(PROJECT, rows).unwrap()
    }
}

fn row(kind: &str, key: &str, content: &str, at: u32) -> AgentMemoryRow {
    AgentMemoryRow {
        id: AgentMemoryKey {
            identity_key: PROJECT.into(),
            kind: kind.into(),
            key: key.into(),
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

fn topic(description: &str, modified: &str, body: &str) -> String {
    format!(
        "---\nname: Deploy\ndescription: {description}\nmetadata:\n  type: project\n  modified: {modified}\n---\n{body}\n"
    )
}

fn holds(text: &str) -> Option<String> {
    Some(sha256_hex(text))
}

#[test]
fn a_folder_name_is_only_computed_for_paths_whose_rule_is_known() {
    assert_eq!(
        folder_name(Path::new("/Users/me/.cache/my-app")).as_deref(),
        Some("-Users-me--cache-my-app")
    );
    for path in [
        "C:\\work\\app",
        "/home/me/앱",
        "/home/me/my app",
        &format!("/{}", "a".repeat(PATH_MAX)),
    ] {
        assert_eq!(folder_name(Path::new(path)), None, "{path}");
    }
}

#[test]
fn a_topic_that_arrives_is_written_and_linked_and_nothing_else_of_the_index_changes() {
    let b = Fixture::new();
    b.write("own.md", "own\n");
    b.write(INDEX, "# Notes\r\n- [Own](own.md) - mine\r\nplain fact");
    let mut cursor = None;
    let first = b.export(&mut cursor);
    assert_eq!(first.export.rows.len(), 2, "the topic and its entry");
    let text = topic("where it goes", "1", "To the mini.");

    let outcomes = b.apply(&[row(TOPIC_KIND, TOPIC, &text, 1)]);

    assert_eq!(outcomes, [landed(holds(&text), true)]);
    assert_eq!(b.read(TOPIC).as_deref(), Some(text.as_str()));
    let own = "# Notes\r\n- [Own](own.md) - mine\r\nplain fact\r\n";
    let made = "- [Deploy](deploy.md) — where it goes";
    assert_eq!(b.read(INDEX).unwrap(), format!("{own}{made}\r\n"));
    let again = b.export(&mut cursor);
    assert!(again.export.rows.is_empty(), "an echo: {:?}", again.export);

    // The peer's own line takes the place of the made one.
    let line = "- [Deploy](deploy.md) — read before every release";
    let outcomes = b.apply(&[row(INDEX_KIND, TOPIC, line, 2)]);
    assert_eq!(outcomes, [landed(holds(line), true)]);
    assert_eq!(b.read(INDEX).unwrap(), format!("{own}{line}\r\n"));
    assert!(b.export(&mut cursor).export.rows.is_empty());

    // A line both have stays as it is here, until the peer changed the one that is here.
    let theirs = "- [Own](own.md) - theirs";
    b.apply(&[row(INDEX_KIND, "own.md", theirs, 3)]);
    assert!(b.read(INDEX).unwrap().contains("[Own](own.md) - mine"));
    let follows = AgentMemoryRow {
        parent_sha256: holds("- [Own](own.md) - mine"),
        ..row(INDEX_KIND, "own.md", theirs, 4)
    };
    b.apply(&[follows]);
    assert_eq!(
        b.read(INDEX).unwrap(),
        format!("# Notes\r\n{theirs}\r\nplain fact\r\n{line}\r\n")
    );
}

#[test]
fn a_topic_changed_on_both_sides_keeps_both_until_the_copy_is_removed() {
    let b = Fixture::new();
    b.write(TOPIC, "ours\n");
    b.write(INDEX, "- [Deploy](deploy.md)\n");
    let mut cursor = None;
    b.export(&mut cursor);
    let theirs = row(TOPIC_KIND, TOPIC, "theirs\n", 1);

    for _ in 0..2 {
        let outcomes = b.apply(std::slice::from_ref(&theirs));
        assert_eq!(outcomes, [landed(holds("ours\n"), false)]);
    }

    let copies: Vec<String> = b
        .names()
        .into_iter()
        .filter(|name| name.contains(CONFLICT_MARK))
        .collect();
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert!(copies[0].starts_with("deploy.sync-conflict-") && copies[0].ends_with("-a.md"));
    assert_eq!(b.read(&copies[0]).as_deref(), Some("theirs\n"));
    assert_eq!(b.read(TOPIC).as_deref(), Some("ours\n"));
    assert_eq!(b.read(INDEX).as_deref(), Some("- [Deploy](deploy.md)\n"));
    assert!(
        b.export(&mut cursor).export.rows.is_empty(),
        "no copy goes out"
    );

    std::fs::remove_file(b.memory.join(&copies[0])).unwrap();
    let rows = b.exports_after_two_looks(&mut cursor);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content, "ours\n");
    let settled = Ancestor {
        content_sha256: theirs.content_sha256.clone(),
        deleted: false,
        hlc: theirs.hlc.clone(),
    };
    assert_eq!(rows[0].supersedes, [settled]);
}

#[test]
fn a_copy_from_an_earlier_day_is_still_the_copy_after_a_start_over() {
    let b = Fixture::new();
    b.write(TOPIC, "ours\n");
    let mut cursor = None;
    b.export(&mut cursor);
    let theirs = row(TOPIC_KIND, TOPIC, "theirs\n", 1);
    b.apply(std::slice::from_ref(&theirs));
    let copy = b.names().into_iter().find(|n| n.contains(CONFLICT_MARK));
    let earlier = "deploy.sync-conflict-20200101-a.md";
    std::fs::rename(b.memory.join(copy.unwrap()), b.memory.join(earlier)).unwrap();
    std::fs::remove_file(b.files.state_path(PROJECT)).unwrap();
    assert!(b.export(&mut cursor).export.restarted);

    b.apply(std::slice::from_ref(&theirs));

    assert_eq!(b.names(), [TOPIC, earlier]);
    std::fs::remove_file(b.memory.join(earlier)).unwrap();
    let rows = b.exports_after_two_looks(&mut cursor);
    assert_eq!(rows[0].supersedes[0].content_sha256, theirs.content_sha256);
}

#[test]
fn a_line_settled_by_removing_it_too_is_settled_by_the_made_one() {
    let b = Fixture::new();
    b.write(TOPIC, "text\n");
    let ours = "- [Deploy](deploy.md) — ours";
    b.write(INDEX, &format!("{ours}\n"));
    let mut cursor = None;
    b.export(&mut cursor);
    let theirs = row(INDEX_KIND, TOPIC, "- [Deploy](deploy.md) — theirs", 1);
    b.apply(std::slice::from_ref(&theirs));
    let copy = b.names().into_iter().find(|n| n.contains(CONFLICT_MARK));
    std::fs::remove_file(b.memory.join(copy.unwrap())).unwrap();
    std::fs::remove_file(b.memory.join(INDEX)).unwrap();

    // Without an index nobody can tell what the owner decided.
    assert!(b.exports_after_two_looks(&mut cursor).is_empty());
    b.write(INDEX, "# Notes\n");
    let mut before = cursor.clone();
    let rows = b.export(&mut cursor).export.rows;

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content, "- [deploy](deploy.md)");
    assert_eq!(rows[0].parent_sha256, holds(ours));
    assert_eq!(rows[0].supersedes[0].content_sha256, theirs.content_sha256);
    let mut taken = cursor.clone();
    assert!(b.export(&mut taken).export.rows.is_empty());
    assert_eq!(b.read(INDEX).as_deref(), Some("# Notes\n"));

    // A store that did not take that export still names the cursor before it.
    let again = b.export(&mut before).export.rows;
    let line = again.iter().find(|row| row.id.kind == INDEX_KIND).unwrap();
    assert_eq!(line.content, rows[0].content);
    assert_eq!(line.supersedes, rows[0].supersedes);
}

#[test]
fn a_copy_of_a_text_another_machine_had_later_settles_that_one_too() {
    let b = Fixture::new();
    b.write(TOPIC, "ours\n");
    let mut cursor = None;
    b.export(&mut cursor);
    let later = row(TOPIC_KIND, TOPIC, "theirs\n", 2);
    b.apply(&[row(TOPIC_KIND, TOPIC, "theirs\n", 1)]);
    b.apply(std::slice::from_ref(&later));
    let names = b.names();
    let copies: Vec<_> = names.iter().filter(|n| n.contains(CONFLICT_MARK)).collect();
    assert_eq!(copies.len(), 1, "{names:?}");

    std::fs::remove_file(b.memory.join(copies[0])).unwrap();
    let rows = b.exports_after_two_looks(&mut cursor);

    assert_eq!(rows[0].supersedes[0].hlc, later.hlc);
}

#[test]
fn a_folder_without_an_identity_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let mut folder = Folder::at(dir.path()).unwrap();
    assert_eq!(folder.problem(), None);
    folder.id.clear();
    assert!(folder.problem().unwrap().starts_with("DELETIONS_STAY:"));
    // Nothing is there yet.
    folder.path.push("memory");
    assert_eq!(folder.problem(), None);
}

#[test]
fn a_copy_goes_when_a_version_that_replaces_it_arrives_unless_it_was_edited() {
    for edited in [false, true] {
        let b = Fixture::new();
        b.write(TOPIC, "ours\n");
        b.export(&mut None);
        let theirs = row(TOPIC_KIND, TOPIC, "theirs\n", 1);
        b.apply(std::slice::from_ref(&theirs));
        let copy = b.names().into_iter().find(|n| n.contains(CONFLICT_MARK));
        let copy = copy.unwrap();
        if edited {
            b.write(&copy, "theirs, and more\n");
        }

        let both = AgentMemoryRow {
            parent_sha256: holds("ours\n"),
            supersedes: vec![Ancestor {
                content_sha256: theirs.content_sha256.clone(),
                deleted: false,
                hlc: theirs.hlc.clone(),
            }],
            ..row(TOPIC_KIND, TOPIC, "both\n", 2)
        };
        assert_eq!(b.apply(&[both]), [landed(holds("both\n"), true)]);

        assert_eq!(b.read(TOPIC).as_deref(), Some("both\n"));
        assert_eq!(b.read(&copy).is_some(), edited);
    }
}

#[test]
fn a_tombstone_removes_only_the_version_it_names_and_its_line() {
    let b = Fixture::new();
    b.write(TOPIC, "text\n");
    b.write("kept.md", "text\n");
    b.write(INDEX, "- [Deploy](deploy.md)\n- [Kept](kept.md)\n");
    let mut cursor = None;
    b.export(&mut cursor);
    b.write("kept.md", "changed since\n");
    let gone = |key: &str| AgentMemoryRow {
        content: String::new(),
        parent_sha256: holds("text\n"),
        deleted: true,
        ..row(TOPIC_KIND, key, "text\n", 5)
    };

    let outcomes = b.apply(&[gone(TOPIC), gone("kept.md")]);

    assert_eq!(
        outcomes,
        [landed(None, true), landed(holds("changed since\n"), false)]
    );
    assert_eq!(b.names(), [INDEX, "kept.md"]);
    assert_eq!(b.read(INDEX).as_deref(), Some("- [Kept](kept.md)\n"));
    // The deleted version does not come back; a later one does.
    let old = row(TOPIC_KIND, TOPIC, "text\n", 4);
    assert_eq!(b.apply(&[old]), [landed(None, true)]);
    assert_eq!(b.read(TOPIC), None);
    let new = row(TOPIC_KIND, TOPIC, "text\n", 6);
    assert_eq!(b.apply(&[new]), [landed(holds("text\n"), true)]);
}

#[test]
fn a_deleted_topic_goes_out_once_with_its_line() {
    let b = Fixture::new();
    b.write(TOPIC, "text\n");
    b.write("kept.md", "kept\n");
    b.write(INDEX, "- [Deploy](deploy.md) - x\n");
    let mut cursor = None;
    b.export(&mut cursor);
    std::fs::remove_file(b.memory.join(TOPIC)).unwrap();

    let rows = b.exports_after_two_looks(&mut cursor);

    let gone: Vec<_> = rows
        .iter()
        .map(|r| (r.id.kind.as_str(), r.deleted))
        .collect();
    assert_eq!(gone, [(TOPIC_KIND, true), (INDEX_KIND, true)]);
    assert_eq!(Some(rows[0].content_sha256.clone()), holds("text\n"));
    assert!(b.export(&mut cursor).export.rows.is_empty());

    // One that is back at the second look was never deleted.
    b.write(TOPIC, "text\n");
    b.export(&mut cursor);
    std::fs::remove_file(b.memory.join("kept.md")).unwrap();
    b.export(&mut cursor);
    b.write("kept.md", "kept\n");
    assert!(b.export(&mut cursor).export.rows.is_empty());
}

#[test]
fn files_missing_from_another_or_a_cleared_folder_are_no_deletions() {
    let elsewhere = |b: &Fixture| b.dir.path().join("elsewhere");
    // What happened to the folder, and how many of its four topics are left.
    let cases: [(&str, &dyn Fn(&Fixture), usize); 4] = [
        (
            "mostly emptied",
            &|b| {
                for name in ["1.md", "2.md", "3.md"] {
                    std::fs::remove_file(b.memory.join(name)).unwrap();
                }
            },
            1,
        ),
        (
            "removed",
            &|b| std::fs::remove_dir_all(&b.memory).unwrap(),
            0,
        ),
        (
            "made again, empty",
            &|b| {
                std::fs::rename(&b.memory, elsewhere(b)).unwrap();
                std::fs::create_dir(&b.memory).unwrap();
            },
            0,
        ),
        (
            "restored from before the last topic",
            &|b| {
                std::fs::rename(&b.memory, elsewhere(b)).unwrap();
                for name in ["1.md", "2.md", "3.md"] {
                    b.write(name, name);
                }
            },
            3,
        ),
    ];
    for (what, happens, left) in cases {
        let b = Fixture::new();
        for name in ["1.md", "2.md", "3.md", "4.md"] {
            b.write(name, name);
        }
        let mut cursor = None;
        assert!(!b.export(&mut cursor).export.restarted);
        happens(&b);

        // Nothing of a peer is written on top before the change was taken in.
        b.list();
        let error = b.files.apply(PROJECT, &[]).unwrap_err();
        assert_eq!(error.code, "CHANGED", "{what}");
        let export = b.export(&mut cursor).export;
        assert!(export.restarted, "{what}");
        assert_eq!(export.rows.len(), left, "{what}");
        assert!(export
            .rows
            .iter()
            .all(|r| !r.deleted && r.parent_sha256.is_none()));

        let next = b.export(&mut cursor).export;
        assert!(!next.restarted && next.rows.is_empty(), "{what}");
    }
}

#[test]
fn a_lost_state_is_a_start_over() {
    let b = Fixture::new();
    b.write(TOPIC, "text\n");
    let mut cursor = None;
    b.export(&mut cursor);
    std::fs::remove_file(b.files.state_path(PROJECT)).unwrap();
    let export = b.export(&mut cursor).export;
    assert!(export.restarted);
    assert_eq!(export.rows.len(), 1);
}

#[test]
fn a_line_waits_for_its_topic_and_two_different_lines_are_a_conflict() {
    let b = Fixture::new();
    let line = "- [Deploy](deploy.md) — read first";
    assert_eq!(b.apply(&[row(INDEX_KIND, TOPIC, line, 1)]), [RETRY]);
    // In one batch the topic goes first, whatever the order.
    let rows = [
        row(INDEX_KIND, TOPIC, line, 1),
        row(TOPIC_KIND, TOPIC, "text\n", 2),
    ];
    let outcomes = b.apply(&rows);
    assert_eq!(
        outcomes,
        [landed(holds(line), true), landed(holds("text\n"), true)]
    );
    assert_eq!(b.read(INDEX).unwrap(), format!("{line}\n"));

    let theirs = row(INDEX_KIND, TOPIC, "- [Deploy](deploy.md) — read last", 3);
    for _ in 0..2 {
        let outcomes = b.apply(std::slice::from_ref(&theirs));
        assert_eq!(outcomes, [landed(holds(line), false)]);
    }
    assert_eq!(b.read(INDEX).unwrap(), format!("{line}\n"));
    let names = b.names();
    let copies: Vec<_> = names.iter().filter(|n| n.contains(CONFLICT_MARK)).collect();
    assert_eq!(copies.len(), 1, "{names:?}");
    assert!(copies[0].starts_with("MEMORY.deploy.sync-conflict-"));
    assert_eq!(b.read(copies[0]).as_ref(), Some(&theirs.content));
}

#[test]
fn a_tombstone_leaves_a_line_that_was_edited() {
    let b = Fixture::new();
    b.write(TOPIC, "text\n");
    b.write("kept.md", "text\n");
    b.write(INDEX, "- [Deploy](deploy.md) - old\n");
    b.export(&mut None);
    b.write(INDEX, "- [Deploy](deploy.md) - what only this line says\n");
    let gone = |kind: &str, text: &str| AgentMemoryRow {
        content: String::new(),
        deleted: true,
        ..row(kind, TOPIC, text, 5)
    };

    b.apply(&[
        gone(TOPIC_KIND, "text\n"),
        gone(INDEX_KIND, "- [Deploy](deploy.md) - old"),
    ]);

    assert_eq!(b.read(TOPIC), None);
    assert!(b.read(INDEX).unwrap().contains("what only this line says"));
}

#[test]
fn the_session_a_topic_came_from_stays_here() {
    let b = Fixture::new();
    let text = "---\nname: x\nmetadata:\n  type: project\n  originSessionId: 1-2-3\n---\noriginSessionId: text\n";
    b.write(TOPIC, text);
    let rows = b.export(&mut None).export.rows;
    let sent = text.replace("  originSessionId: 1-2-3\n", "");
    assert_eq!(rows[0].content, sent);
    // What went out is what is here: the peer's next version replaces it.
    let next = AgentMemoryRow {
        parent_sha256: holds(&sent),
        ..row(TOPIC_KIND, TOPIC, "next\n", 3)
    };
    assert_eq!(b.apply(&[next]), [landed(holds("next\n"), true)]);
}

#[test]
fn a_new_time_stamp_or_other_line_endings_are_no_new_version() {
    let b = Fixture::new();
    let text = topic("d", "1", "body");
    b.write(TOPIC, &text);
    let mut cursor = None;
    b.export(&mut cursor);

    b.write(TOPIC, &topic("d", "2", "body").replace('\n', "\r\n"));
    assert!(b.export(&mut cursor).export.rows.is_empty());
    // So a version that follows the exported one replaces it.
    let next = AgentMemoryRow {
        parent_sha256: holds(&text),
        ..row(TOPIC_KIND, TOPIC, "next\n", 3)
    };
    assert_eq!(b.apply(&[next]), [landed(holds("next\n"), true)]);

    // The same word outside the metadata is content.
    let (one, two) = ("---\nmodified: 1\n---\nx\n", "---\nmodified: 2\n---\nx\n");
    assert_ne!(topic_hash(one), topic_hash(two));
    assert_ne!(
        topic_hash(&topic("d", "1", "x")),
        topic_hash(&topic("d", "1", "y"))
    );
}

#[test]
fn an_edit_saved_before_the_apply_is_never_overwritten() {
    let b = Fixture::new();
    b.write(TOPIC, "old\n");
    b.write("other.md", "other\n");
    b.export(&mut None);
    b.write(TOPIC, "a session wrote this\n");
    let next = AgentMemoryRow {
        parent_sha256: holds("old\n"),
        ..row(TOPIC_KIND, TOPIC, "theirs\n", 3)
    };
    assert_eq!(
        b.apply(&[next]),
        [landed(holds("a session wrote this\n"), false)]
    );
    assert_eq!(b.read(TOPIC).as_deref(), Some("a session wrote this\n"));

    // One saved between the look and the write is seen as well.
    let path = b.memory.join(TOPIC);
    assert_eq!(
        swap(&path, Some("old\n"), Some("theirs\n")),
        Err(FileError::Changed)
    );
    assert_eq!(swap(&path, None, Some("theirs\n")), Err(FileError::Changed));
    assert_eq!(swap(&path, Some("old\n"), None), Err(FileError::Changed));
    assert_eq!(b.read(TOPIC).as_deref(), Some("a session wrote this\n"));

    // A file deleted since the last export is not written before the delete went out.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(b.apply(&[row(TOPIC_KIND, TOPIC, "x\n", 9)]), [RETRY]);
}

#[test]
fn secrets_and_files_that_are_no_topics_neither_leave_nor_enter() {
    let secret = "-----BEGIN PRIVATE KEY-----\n";
    let b = Fixture::new();
    b.write("key.md", secret);
    b.write("CLAUDE.md", "instructions\n");
    b.write("notes.txt", "text\n");
    let export = b.export(&mut None);
    assert!(export.export.rows.is_empty(), "{:?}", export.export);
    assert_eq!(export.left_out, 2, "the key and the instructions");
    let before = b.names();

    let rows = [
        row(TOPIC_KIND, "new.md", secret, 1),
        row(TOPIC_KIND, "CLAUDE.md", "x", 1),
        row(TOPIC_KIND, "agents.md", "x", 1),
        row(TOPIC_KIND, INDEX, "x", 1),
        row(TOPIC_KIND, "../up.md", "x", 1),
        row(TOPIC_KIND, "a\\b.md", "x", 1),
        row(TOPIC_KIND, "nul.md", "x", 1),
        row(TOPIC_KIND, "x.sync-conflict-1-a.md", "x", 1),
        row("settings", "s.md", "x", 1),
        row(INDEX_KIND, "s.md", "two\nlines ](s.md)", 1),
    ];
    let outcomes = b.apply(&rows);

    assert_eq!(outcomes, vec![NEVER; rows.len()]);
    assert_eq!(b.names(), before);
}

#[cfg(unix)]
#[test]
fn links_are_never_followed() {
    use std::os::unix::fs::symlink;
    let b = Fixture::new();
    let outside = b.dir.path().join("outside.md");
    std::fs::write(&outside, "outside\n").unwrap();
    std::fs::create_dir_all(&b.memory).unwrap();
    symlink(&outside, b.memory.join(TOPIC)).unwrap();
    let export = b.export(&mut None);
    assert_eq!((export.export.rows.len(), export.left_out), (0, 1));

    assert_eq!(b.apply(&[row(TOPIC_KIND, TOPIC, "theirs\n", 1)]), [RETRY]);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");

    // A linked memory folder is not Claude Code's own.
    let elsewhere = b.dir.path().join("elsewhere");
    std::fs::rename(&b.memory, &elsewhere).unwrap();
    symlink(&elsewhere, &b.memory).unwrap();
    let listed = b.list();
    assert!(listed.identities.is_empty());
    assert!(listed.unreadable[PROJECT].starts_with("UNSUPPORTED_PATH:"));
}

#[test]
fn names_that_differ_only_by_case_are_not_mixed_up() {
    let b = Fixture::new();
    b.write("Deploy.md", "upper\n");
    b.export(&mut None);

    assert_eq!(b.apply(&[row(TOPIC_KIND, TOPIC, "lower\n", 1)]), [RETRY]);
    // The other half of a rename must not delete the file under its new name.
    let gone = AgentMemoryRow {
        content: String::new(),
        deleted: true,
        ..row(TOPIC_KIND, TOPIC, "upper\n", 2)
    };
    assert_eq!(b.apply(&[gone]), [landed(None, true)]);
    assert_eq!(b.names(), ["Deploy.md"]);
    assert_eq!(b.read("Deploy.md").as_deref(), Some("upper\n"));
}

#[test]
fn worktrees_and_subfolders_share_one_memory_and_a_second_clone_is_reported() {
    let b = Fixture::new();
    let config = b.dir.path().join("claude");
    let sub = b.dir.path().canonicalize().unwrap().join("main/ui");
    std::fs::create_dir_all(&sub).unwrap();
    let folder = folder_name(&sub).unwrap_or_else(|| "folder-of-ui".into());
    session(&config, &folder, &sub);
    b.write(TOPIC, "text\n");
    let listed = b.list();
    assert_eq!(listed.identities.len(), 1);
    assert_eq!(listed.identities[0].watch, [b.memory.clone()]);
    assert!(listed.unreadable.is_empty(), "{listed:?}");

    let mut cursor = None;
    b.export(&mut cursor);
    let second = clone_with_session(&config, b.dir.path(), "a-second");
    write(&second.join("one.md"), "1\n");
    write(&second.join("two.md"), "2\n");
    let listed = b.list();
    // The one that synced stays the one, although the other holds more.
    assert_eq!(listed.identities[0].watch, [b.memory.clone()]);
    assert!(listed.unreadable[PROJECT].starts_with("OTHER_CHECKOUT:"));
    assert!(b.export(&mut cursor).export.rows.is_empty());
}

#[test]
fn a_project_whose_folder_is_unknown_is_reported_and_nothing_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("claude");
    clone_with_session(&config, dir.path(), "my app");
    let projects = config.join("projects");
    std::fs::remove_dir_all(&projects).unwrap();
    // Only a session in a subfolder is known, whose folder is not the one with the memory.
    let sub = dir.path().canonicalize().unwrap().join("my app/ui");
    std::fs::create_dir_all(&sub).unwrap();
    session(&config, "folder-of-ui", &sub);
    let files = ClaudePort::at(config.clone(), false, &dir.path().join("states"), "b").0;

    let listed = files.identities().unwrap();
    assert!(listed.identities.is_empty());
    assert!(listed.unreadable[PROJECT].starts_with("UNSUPPORTED_PATH:"));
    assert!(files
        .apply(PROJECT, &[row(TOPIC_KIND, TOPIC, "x\n", 1)])
        .is_err());
    assert_eq!(names_in(&projects).unwrap(), ["folder-of-ui"]);

    // A session in the checkout itself shows the folder.
    let root = dir.path().canonicalize().unwrap().join("my app");
    session(&config, "whatever-it-is", &root);
    files.identities().unwrap();
    files
        .apply(PROJECT, &[row(TOPIC_KIND, TOPIC, "x\n", 1)])
        .unwrap();
    assert!(projects.join("whatever-it-is/memory/deploy.md").is_file());
}

#[test]
fn a_missing_or_moved_claude_code_is_an_error_and_no_empty_memory() {
    let b = Fixture::new();
    let settings = b.dir.path().join("claude/settings.json");
    write(&settings, "{\"autoMemoryDirectory\": \"~/elsewhere\"}");
    assert_eq!(b.files.identities().unwrap_err().code, "UNSUPPORTED_PATH");
    std::fs::remove_dir_all(b.dir.path().join("claude")).unwrap();
    assert_eq!(b.files.check().unwrap_err().code, "NOT_INSTALLED");
    assert_eq!(b.files.identities().unwrap_err().code, "NOT_INSTALLED");
}

#[test]
fn an_index_longer_than_a_session_reads_is_reported() {
    let b = Fixture::new();
    b.write(INDEX, &"line\n".repeat(INDEX_MAX_LINES));
    assert!(b.list().unreadable.is_empty());
    b.write(INDEX, &"line\n".repeat(INDEX_MAX_LINES + 1));
    let listed = b.list();
    assert!(listed.unreadable[PROJECT].starts_with("INDEX_OVER_CAP:"));
    assert_eq!(listed.identities.len(), 1, "it syncs all the same");
    b.write(INDEX, &"x".repeat(INDEX_MAX_BYTES + 1));
    assert!(b.list().unreadable[PROJECT].starts_with("INDEX_OVER_CAP:"));
}

#[test]
fn a_topic_whose_line_could_not_be_written_is_linked_in_a_later_round() {
    let b = Fixture::new();
    std::fs::create_dir_all(b.memory.join(INDEX)).unwrap();
    b.apply(&[row(TOPIC_KIND, TOPIC, "text\n", 1)]);
    assert_eq!(b.read(TOPIC).as_deref(), Some("text\n"));
    std::fs::remove_dir(b.memory.join(INDEX)).unwrap();
    assert_eq!(b.list().identities[0].version, None, "looked at again");

    b.export(&mut None);

    assert_eq!(b.read(INDEX).as_deref(), Some("- [deploy](deploy.md)\n"));
    assert!(b.list().identities[0].version.is_some());
}

#[test]
fn index_lines_are_found_by_what_they_link() {
    for (line, topics) in [
        ("- [A](a.md) — x", vec!["a.md"]),
        ("[A](./a.md#part)", vec!["a.md"]),
        ("[A](<a b.md>)", vec!["a b.md"]),
        ("[A](a%20b.md)", vec!["a b.md"]),
        ("[A](a.md) and [B](b.md)", vec!["a.md", "b.md"]),
        ("[web](https://x.dev/a.md) [up](../a.md) a.md", vec![]),
    ] {
        assert_eq!(linked_topics(line), topics, "{line}");
    }
    let index = "[A](a.md) and [B](b.md)\n- [A](a.md)\n- [A](a.md) again\nend";
    assert_eq!(
        without_entry(index, "a.md", |_| true),
        "[A](a.md) and [B](b.md)\nend"
    );
    assert_eq!(
        with_entry(index, "a.md", "- [New](a.md)"),
        "[A](a.md) and [B](b.md)\n- [New](a.md)\n- [A](a.md) again\nend"
    );
}

#[test]
fn a_project_is_known_after_its_sessions_were_cleaned_up() {
    let b = Fixture::new();
    b.write(TOPIC, "text\n");
    assert_eq!(b.list().identities.len(), 1);
    std::fs::remove_file(b.memory.with_file_name("s.jsonl")).unwrap();

    let config = b.dir.path().join("claude");
    let later = ClaudePort::at(config, false, &b.dir.path().join("states"), "b").0;

    assert_eq!(later.identities().unwrap().identities.len(), 1);
}

/// Only where the temporary folder has a path whose rule is known.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_two_projects_share_by_its_name_is_not_synced() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("claude");
    let memory = clone_with_session(&config, dir.path(), "a.b");
    write(&memory.join(TOPIC), "whose?\n");
    let files = ClaudePort::at(config, false, &dir.path().join("states"), "b").0;
    assert_eq!(files.identities().unwrap().identities.len(), 1);

    // The same folder name, and no project that has an identity.
    let other = dir.path().canonicalize().unwrap().join("a-b");
    std::fs::create_dir_all(&other).unwrap();
    let line = serde_json::json!({ "cwd": other }).to_string();
    write(&memory.with_file_name("t.jsonl"), &line);

    let listed = files.identities().unwrap();
    assert!(listed.identities.is_empty());
    assert!(listed.unreadable[PROJECT].starts_with("UNSUPPORTED_PATH:"));
}
