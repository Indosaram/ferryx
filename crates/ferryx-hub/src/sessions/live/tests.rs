use super::*;
use crate::agent_control::RecordingControl;
use crate::fleet::{merge_sessions, InventoryEntry};

/// The daemon's fleet watcher as the hub sees it: the paired hosts' rows.
#[derive(Default)]
struct PairedFleet {
    sessions: std::sync::Mutex<Vec<FleetSession>>,
}

impl PairedFleet {
    fn hold(&self, rows: &[(&str, Value)]) {
        *self.sessions.lock().unwrap() = rows
            .iter()
            .flat_map(|(host, entry)| {
                merge_sessions(
                    &std::collections::HashMap::new(),
                    &[InventoryEntry {
                        host_id: (*host).to_owned(),
                        sessions: vec![entry.clone()],
                        error: None,
                        stale: false,
                    }],
                    0,
                )
            })
            .collect();
    }
}

#[async_trait::async_trait]
impl FleetSource for PairedFleet {
    async fn list(&self) -> Result<Vec<FleetSession>> {
        Ok(self.sessions.lock().unwrap().clone())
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

    fleet.hold(&[("studio", entry("b", "idle", None))]);
    let board = shape(&paired_snapshots(Some(&fleet)).await, Utc::now());
    assert_eq!(machines(&board), vec!["studio"]);
    assert!(send_on(&control, Some(&fleet), "mini", "a", "hi").await.is_err());

    // A newly paired host is on the board, with its sessions, as soon as the watcher has rows.
    fleet.hold(&[
        ("mini", entry("a", "blocked", Some(json!({"id": "p1", "question": "Proceed?"})))),
        ("studio", entry("b", "idle", None)),
    ]);
    let board = shape(&paired_snapshots(Some(&fleet)).await, Utc::now());
    assert_eq!(machines(&board), vec!["mini", "studio"]);
    assert_eq!(board["sessions"][0]["machine"], "mini");
    assert_eq!(board["sessions"][0]["state"], "question");
    assert_eq!(board["sessions"][0]["questions"][0]["id"], "p1");
    assert_eq!(board["sessions"][0]["cwd"], "/work/a");
    send_on(&control, Some(&fleet), "mini", "a", "hi").await.unwrap();
    assert!(
        matches!(control.ops().last(), Some((Some(host), AgentOp::Send { .. })) if host == "mini")
    );

    // A forgotten host leaves the watcher, and with it the board and the action targets.
    fleet.hold(&[("studio", entry("b", "idle", None))]);
    let board = shape(&paired_snapshots(Some(&fleet)).await, Utc::now());
    assert_eq!(machines(&board), vec!["studio"]);
    assert!(board["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["machine"] != "mini"));
    assert!(send_on(&control, Some(&fleet), "mini", "a", "hi").await.is_err());
}

#[tokio::test]
async fn board_actions_reach_the_pane_through_agent_control() {
    let control = Arc::new(RecordingControl::default());
    *control.result.lock().unwrap() = json!({
        "session": {"sessionId": "a", "pending": {"id": "prompt-1"}, "screenRevision": "r9"}
    });
    let c = control.as_ref();
    send_on(c, None, "local", "a", " hello ").await.unwrap();
    interrupt_on(c, None, "local", "a").await.unwrap();
    answer_on(c, None, "local", "a", "2", None).await.unwrap();
    answer_on(c, None, "local", "a", "use main", None)
        .await
        .unwrap();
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
    fleet.hold(&[("mini", entry("b", "idle", None))]);
    send_on(c, Some(&fleet), "mini", "b", "hi").await.unwrap();
    assert!(
        matches!(control.ops().last(), Some((Some(host), AgentOp::Send { .. })) if host == "mini")
    );
}
