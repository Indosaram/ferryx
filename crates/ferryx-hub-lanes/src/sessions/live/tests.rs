use super::*;
use crate::agent_control::RecordingControl;
use crate::fleet::{merge_sessions, InventoryEntry};

/// The daemon's fleet watcher as the hub sees it: the paired hosts and their rows.
#[derive(Default)]
struct PairedFleet {
    hosts: std::sync::Mutex<Vec<PairedHost>>,
}

impl PairedFleet {
    /// Follows `hosts`, in host order: whether contact with each is lost, and its list entries.
    fn hold(&self, hosts: &[(&str, bool, Vec<Value>)]) {
        *self.hosts.lock().unwrap() = hosts
            .iter()
            .map(|(host, stale, entries)| PairedHost {
                host_id: (*host).to_owned(),
                stale: *stale,
                sessions: merge_sessions(
                    &std::collections::HashMap::new(),
                    &[InventoryEntry {
                        host_id: (*host).to_owned(),
                        sessions: entries.clone(),
                        error: None,
                        stale: *stale,
                    }],
                    0,
                ),
            })
            .collect();
    }
}

impl PairedHosts for PairedFleet {
    fn hosts(&self) -> Vec<PairedHost> {
        self.hosts.lock().unwrap().clone()
    }
}

fn entry(id: &str, state: &str, pending: Option<Value>) -> Value {
    json!({
        "sessionId": id,
        "agent": "claude",
        "cwd": format!("/work/{id}"),
        "state": state,
        "pending": pending,
        "detail": "editing files",
    })
}

fn live(entries: &[Value]) -> Vec<LiveSession> {
    entries.iter().filter_map(LiveSession::from_entry).collect()
}

#[test]
fn list_entries_map_to_omo_states_and_the_board_keeps_omos_shape() {
    let sessions = live(&[
        entry("a", "idle", None),
        entry("b", "working", None),
        entry(
            "c",
            "blocked",
            Some(json!({"id": "p1", "question": "Proceed?"})),
        ),
        entry("d", "unknown", None),
    ]);
    assert_eq!(
        sessions.iter().map(|s| s.state).collect::<Vec<_>>(),
        vec!["idle", "working", "question", "idle"]
    );
    let board = shape(
        &[
            ("local".into(), Ok(sessions)),
            ("mini".into(), Err("host mini timed out".into())),
        ],
        Utc::now(),
    );
    assert_eq!(board["sessions"][0]["session_id"], "c");
    assert_eq!(board["sessions"][0]["questions"][0]["id"], "p1");
    assert_eq!(board["sessions"][1]["state"], "working");
    assert_eq!(board["counts"]["total"], 4);
    assert_eq!(board["counts"]["idle"], 2);
    assert_eq!(board["machines"][1]["ok"], false);
}

#[tokio::test]
async fn the_board_lists_the_hosts_the_fleet_watcher_follows() {
    let fleet = PairedFleet::default();
    let control = RecordingControl::default();
    let machines = |board: &Value| -> Vec<String> {
        board["machines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|machine| machine["machine"].as_str().unwrap().to_owned())
            .collect()
    };

    fleet.hold(&[("studio", false, vec![entry("b", "idle", None)])]);
    let board = shape(&paired_snapshots(Some(&fleet)), Utc::now());
    assert_eq!(machines(&board), vec!["studio"]);
    assert!(send_on(&control, Some(&fleet), "mini", "a", "hi")
        .await
        .is_err());

    // A newly paired host is on the board, with its sessions, as soon as the watcher has rows.
    fleet.hold(&[
        (
            "mini",
            false,
            vec![entry(
                "a",
                "blocked",
                Some(json!({"id": "p1", "question": "Proceed?"})),
            )],
        ),
        ("studio", false, vec![entry("b", "idle", None)]),
    ]);
    let board = shape(&paired_snapshots(Some(&fleet)), Utc::now());
    assert_eq!(machines(&board), vec!["mini", "studio"]);
    assert_eq!(board["sessions"][0]["machine"], "mini");
    assert_eq!(board["sessions"][0]["state"], "question");
    assert_eq!(board["sessions"][0]["questions"][0]["id"], "p1");
    assert_eq!(board["sessions"][0]["cwd"], "/work/a");
    send_on(&control, Some(&fleet), "mini", "a", "hi")
        .await
        .unwrap();
    assert!(
        matches!(control.ops().last(), Some((Some(host), AgentOp::Send { .. })) if host == "mini")
    );

    // A forgotten host leaves the watcher, and with it the board and the action targets.
    fleet.hold(&[("studio", false, vec![entry("b", "idle", None)])]);
    let board = shape(&paired_snapshots(Some(&fleet)), Utc::now());
    assert_eq!(machines(&board), vec!["studio"]);
    assert!(board["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["machine"] != "mini"));
    assert!(send_on(&control, Some(&fleet), "mini", "a", "hi")
        .await
        .is_err());
}

/// A paired host the watcher lost contact with is reported unreachable, as a hung local host is,
/// never with its last sessions as live. A host with no session is listed and can be acted on.
#[tokio::test]
async fn an_unreachable_paired_host_is_not_live_and_an_empty_one_is_listed() {
    let fleet = PairedFleet::default();
    let control = RecordingControl::default();
    fleet.hold(&[
        ("empty", false, Vec::new()),
        ("mini", true, vec![entry("a", "working", None)]),
    ]);
    let board = shape(&paired_snapshots(Some(&fleet)), Utc::now());
    assert_eq!(
        board["machines"],
        json!([
            {"machine": "empty", "ok": true, "error": null, "session_count": 0},
            {"machine": "mini", "ok": false, "error": "host mini is unreachable", "session_count": 0},
        ])
    );
    assert_eq!(board["sessions"], json!([]));
    assert_eq!(board["counts"]["working"], 0);

    send_on(&control, Some(&fleet), "empty", "a", "hi")
        .await
        .unwrap();
    assert!(
        matches!(control.ops().last(), Some((Some(host), AgentOp::Send { .. })) if host == "empty")
    );
    // An unreachable host is still a paired host: the action goes out and fails or not there.
    interrupt_on(&control, Some(&fleet), "mini", "a")
        .await
        .unwrap();
    assert!(
        matches!(control.ops().last(), Some((Some(host), AgentOp::Stop { .. })) if host == "mini")
    );
}

#[tokio::test]
async fn board_actions_reach_the_pane_through_agent_control() {
    let control = Arc::new(RecordingControl::default());
    *control.result.lock().unwrap() = json!({
        "session": {"sessionId": "a", "pending": {"id": "prompt-1", "options": [{"label": "Allow"}, {"label": "Deny"}]}, "screenRevision": "r9"}
    });
    let c = control.as_ref();
    send_on(c, None, "local", "a", " hello ").await.unwrap();
    interrupt_on(c, None, "local", "a").await.unwrap();
    answer_on(
        c,
        None,
        "local",
        "a",
        "2",
        Some("prompt-1"),
        Some("r9"),
        None,
    )
    .await
    .unwrap();
    answer_on(c, None, "local", "a", "use main", None, None, None)
        .await
        .unwrap();
    // A number without the card it was read from, or past its options, picks nothing.
    let sent = control.ops().len();
    assert!(answer_on(c, None, "local", "a", "2", None, None, None)
        .await
        .is_err());
    assert!(answer_on(
        c,
        None,
        "local",
        "a",
        "3",
        Some("prompt-1"),
        Some("r9"),
        None
    )
    .await
    .is_err());
    assert!(answer_on(
        c,
        None,
        "local",
        "a",
        "1",
        Some("prompt-1"),
        Some("r8"),
        None
    )
    .await
    .is_err());
    assert!(control.ops()[sent..]
        .iter()
        .all(|(_, op)| matches!(op, AgentOp::Read { .. })));
    control.ops.lock().unwrap().truncate(sent);
    assert!(send_on(c, None, "local", "a", "  ").await.is_err());
    assert!(send_on(c, None, "nowhere", "a", "hi").await.is_err());
    let ops = control.ops();
    assert!(
        matches!(&ops[0], (None, AgentOp::Send { session_id, text, .. }) if session_id == "a" && text == "hello")
    );
    assert!(matches!(&ops[1], (None, AgentOp::Stop { .. })));
    assert!(matches!(&ops[2], (None, AgentOp::Read { .. })));
    assert!(
        matches!(&ops[3], (None, AgentOp::Answer { prompt_id, screen_revision, answer, .. })
        if prompt_id == "prompt-1" && screen_revision == "r9" && answer == &json!({"optionIndex": 1}))
    );
    assert!(
        matches!(&ops[5], (None, AgentOp::Answer { answer, .. }) if answer == &json!({"customText": "use main"}))
    );

    // A paired host the fleet watcher follows is a valid target.
    let fleet = PairedFleet::default();
    fleet.hold(&[("mini", false, vec![entry("b", "idle", None)])]);
    send_on(c, Some(&fleet), "mini", "b", "hi").await.unwrap();
    assert!(
        matches!(control.ops().last(), Some((Some(host), AgentOp::Send { .. })) if host == "mini")
    );
}
