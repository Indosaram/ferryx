use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::{json, Value};

use super::*;

type Call = (Vec<String>, Option<Value>);

/// A port over a scripted mhc and the calls it got.
fn scripted(
    agents: &Path,
    answers: impl IntoIterator<Item = Result<String, PortError>>,
) -> (MhcPort, Arc<Mutex<Vec<Call>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let answers = Mutex::new(answers.into_iter().collect::<VecDeque<_>>());
    let port = MhcPort {
        agents: agents.to_owned(),
        run: Arc::new({
            let calls = Arc::clone(&calls);
            move |args, stdin| {
                calls.lock().unwrap().push((
                    args.iter().map(|arg| (*arg).to_owned()).collect(),
                    stdin.map(|bytes| serde_json::from_slice(&bytes).unwrap()),
                ));
                let answer = answers.lock().unwrap().pop_front().unwrap();
                answer.map(String::into_bytes)
            }
        }),
    };
    (port, calls)
}

fn row(key: &str, content: &str) -> AgentMemoryRow {
    AgentMemoryRow {
        id: AgentMemoryKey {
            identity_key: "p-1".into(),
            kind: "file".into(),
            key: key.into(),
        },
        content: content.into(),
        content_sha256: "c0".into(),
        parent_sha256: None,
        deleted: false,
        origin_machine: "mach-b".into(),
        hlc: "1".into(),
        supersedes: vec![Ancestor {
            content_sha256: "old".into(),
            deleted: false,
            hlc: "0".into(),
        }],
        revision: 7,
    }
}

#[test]
fn the_memory_root_is_the_configured_one_or_omos() {
    let home = Path::new("home");
    assert_eq!(memory_root(home, None), home.join(".omo").join("memory"));
    assert_eq!(
        memory_root(home, Some(" ")),
        home.join(".omo").join("memory")
    );
    assert_eq!(memory_root(home, Some("mem")), home.join("mem"));
}

#[tokio::test]
async fn an_mhc_without_the_sync_commands_is_too_old() {
    let dir = tempfile::tempdir().unwrap();
    let old = "usage: mhc memory <command>\n  search\n  remember\n";
    let new = "usage: mhc memory <command>\n  sync-identities\n  sync-export\n  sync-apply\n";
    let (port, _) = scripted(dir.path(), [Ok(old.into()), Ok(new.into())]);
    assert_eq!(port.status().await.unwrap_err().code, "MHC_TOO_OLD");
    assert_eq!(port.status().await, Ok(()));
}

/// It has the commands, but its apply does not say what the store holds.
#[tokio::test]
async fn an_mhc_from_before_the_sync_contract_is_too_old() {
    let dir = tempfile::tempdir().unwrap();
    let old = json!({"machine": "m", "identities": []}).to_string();
    let (port, _) = scripted(dir.path(), [Ok(old)]);
    let group = SupervisorId::parse("work").unwrap();
    assert_eq!(
        port.identities(&group).await.unwrap_err().code,
        "MHC_TOO_OLD"
    );
}

#[tokio::test]
async fn an_empty_identity_list_is_an_error_only_where_mhc_has_stores() {
    let dir = tempfile::tempdir().unwrap();
    let answer = |empty: usize| {
        Ok(json!({
            "machine": "m", "sync_contract": 2, "identities": [], "skipped": [], "empty": empty,
        })
        .to_string())
    };
    let (port, _) = scripted(dir.path(), [answer(0), answer(0), answer(1)]);
    let group = SupervisorId::parse("work").unwrap();
    assert_eq!(port.identities(&group).await, Ok(PortIdentities::default()));

    std::fs::create_dir_all(dir.path().join("p-1").join("repo").join(".git")).unwrap();
    let error = port.identities(&group).await.unwrap_err();
    assert_eq!(error.code, "IDENTITIES_EMPTY");
    // Nobody committed to that store yet: nothing to sync and nothing wrong.
    assert_eq!(port.identities(&group).await, Ok(PortIdentities::default()));
}

#[tokio::test]
async fn identities_leave_out_other_bots_supervisors_and_move_with_head_or_a_bank() {
    let dir = tempfile::tempdir().unwrap();
    let bank = dir.path().join("bank.sqlite");
    std::fs::write(&bank, "1").unwrap();
    let identity = |key: &str, head: &str| {
        json!({
            "identity_key": key,
            "repo": dir.path().join(key).join("repo"),
            "head": head,
            "banks": ["bank"],
            "bank_paths": [&bank],
        })
    };
    let own = ferryx_hub::supervisor::memory_name_for(&SupervisorId::parse("work").unwrap());
    let other = ferryx_hub::supervisor::memory_name_for(&SupervisorId::parse("play").unwrap());
    let listed = |head: &str| {
        Ok(json!({
            "machine": "m",
            "sync_contract": 2,
            "identities": [identity("p-1", head), identity(&own, "h"), identity(&other, "h")],
            "skipped": [
                {"identity_key": "p-2", "reason": "private words"},
                {"identity_key": &other, "reason": "private words"},
            ],
        })
        .to_string())
    };
    let (port, calls) = scripted(
        dir.path(),
        [listed("h1"), listed("h1"), listed("h2"), listed("h2")],
    );
    let group = SupervisorId::parse("work").unwrap();
    let listed = port.identities(&group).await.unwrap();
    assert_eq!(listed.unreadable.keys().collect::<Vec<_>>(), ["p-2"]);
    assert!(!listed.unreadable["p-2"].contains("private words"));
    let first = listed.identities;
    assert_eq!(
        first.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(),
        ["p-1", own.as_str()]
    );
    assert_eq!(
        first[0].watch,
        [dir.path()
            .join("p-1")
            .join("repo")
            .join(".git")
            .join("refs")
            .join("heads")]
    );
    assert_eq!(port.identities(&group).await.unwrap().identities, first);
    let moved = port.identities(&group).await.unwrap().identities;
    assert_ne!(moved[0].version, first[0].version);
    std::fs::write(&bank, "longer").unwrap();
    assert_ne!(
        port.identities(&group).await.unwrap().identities[0].version,
        moved[0].version
    );
    assert_eq!(calls.lock().unwrap()[0].0, ["sync-identities", "--json"]);
}

#[tokio::test]
async fn an_export_carries_the_cursor_both_ways() {
    let dir = tempfile::tempdir().unwrap();
    let answer = |identity: &str| {
        Ok(json!({
            "identity_key": identity,
            "machine": "m",
            "since": "c1",
            "cursor": "c2",
            "full": false,
            "rows": [{
                "kind": "file", "key": "notes/x.md", "content": "text", "content_sha256": "s1",
                "parent_sha256": "s0", "deleted": false, "origin_machine": "m", "hlc": "9",
                "merged": [{"content_sha256": "s2", "hlc": "7"}], "shared_with": ["path-1"],
            }, {
                "kind": "file", "key": "notes/y.md", "content": "text", "content_sha256": "s1",
                "parent_sha256": null, "deleted": false, "origin_machine": "m", "hlc": "8",
            }],
            "refused": [{"kind": "file", "key": "notes/s.md", "reason": "looks like a secret"}],
            "skipped": [{"kind": "recall", "key": "*", "reason": "recall banks: locked"}],
        })
        .to_string())
    };
    let (port, calls) = scripted(dir.path(), [answer("p-1"), answer("p-2")]);
    let PortExport { export, left_out } = port.export("p-1", Some("c1")).await.unwrap();
    assert_eq!(left_out, 2);
    assert_eq!(export.cursor, "c2");
    assert_eq!(export.rows.len(), 2);
    assert_eq!(
        export.rows[0].supersedes,
        [Ancestor {
            content_sha256: "s2".into(),
            deleted: false,
            hlc: "7".into(),
        }]
    );
    assert!(export.rows[1].supersedes.is_empty());
    assert_eq!(
        export.shared_with,
        [(export.rows[0].id.clone(), vec!["path-1".to_owned()])].into()
    );
    assert_eq!(export.rows[0].id.identity_key, "p-1");
    assert_eq!(export.rows[0].parent_sha256.as_deref(), Some("s0"));
    assert_eq!(
        calls.lock().unwrap()[0].0,
        [
            "sync-export",
            "--identity-key",
            "p-1",
            "--json",
            "--since",
            "c1"
        ]
    );
    assert_eq!(
        port.export("p-1", None).await.unwrap_err().code,
        "INVALID_ANSWER"
    );
}

/// The word says nothing about what the store holds; the two fields do.
#[tokio::test]
async fn an_apply_says_what_mhc_holds_and_a_missing_outcome_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let outcome = |key: &str, word: &str, holds: Option<&str>, contains: bool| {
        json!({
            "kind": "file", "key": key, "origin_machine": "b", "outcome": word,
            "holds_sha256": holds, "contains": contains,
        })
    };
    let answer = json!({
        "identity_key": "p-1", "machine": "m", "status": "partial", "rows": 5, "applied": 3,
        "conflicts": [], "commits": [],
        "outcomes": [
            outcome("taken", "written", Some("c0"), true),
            outcome("newer", "already-applied", Some("c9"), true),
            outcome("beside", "conflict", Some("c8"), false),
            outcome("gone", "removed", None, true),
        ],
        "refused": [
            {"index": 4, "kind": "file", "key": "lost", "reason": "too large"},
            {"kind": "file", "key": "off", "reason": "turned off", "permanent": true},
        ],
        "recovered": [],
    });
    let (port, calls) = scripted(dir.path(), [Ok(answer.to_string())]);
    let keys = ["taken", "newer", "beside", "gone", "lost", "off"];
    let rows: Vec<_> = keys.iter().map(|key| row(key, "text")).collect();
    let landed = |holds: Option<&str>, contains| RowOutcome::Landed {
        holds: holds.map(str::to_owned),
        contains,
    };
    assert_eq!(
        port.apply("p-1", &rows).await.unwrap(),
        [
            landed(Some("c0"), true),
            landed(Some("c9"), true),
            landed(Some("c8"), false),
            landed(None, true),
            RowOutcome::Refused { permanent: false },
            RowOutcome::Refused { permanent: true },
        ]
    );

    let (args, stdin) = calls.lock().unwrap()[0].clone();
    assert_eq!(args, ["sync-apply", "--json"]);
    let stdin = stdin.unwrap();
    assert_eq!(stdin["identity_key"], "p-1");
    assert_eq!(
        stdin["rows"][0],
        json!({
            "kind": "file", "key": "taken", "content": "text", "content_sha256": "c0",
            "parent_sha256": null, "deleted": false, "origin_machine": "mach-b", "hlc": "1",
            "merged": [{"content_sha256": "old", "hlc": "0"}],
        })
    );
}

#[tokio::test]
async fn an_answer_that_does_not_parse_is_not_quoted() {
    let dir = tempfile::tempdir().unwrap();
    let (port, _) = scripted(dir.path(), [Ok(r#"{"cursor": "secret memory"}"#.into())]);
    let error = port.export("p-1", None).await.unwrap_err();
    assert!(!error.to_string().contains("secret memory"));
}
