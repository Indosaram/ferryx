//! The content half of the device continuity plan: every viewer of one session ends with the same
//! screen, the same scrollback and the same conversation.

use crate::harness::{bounded, step, Pair};
use crate::scenarios::{attach, find_object, process, spawn, Pane};
use ferryx_daemon::daemon::protocol::{DaemonResponse, DaemonStreamMessage};
use ferryx_daemon_client::daemon::client::DaemonAttachment;
use ferryx_reference_chat::mirror::RemoteTerminalMirror;
use ferryx_reference_chat::protocol::RemoteGridFrame;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write as _;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

const COLS: u16 = 80;
const ROWS: u16 = 24;
/// Scrollback lines compared between the viewers.
const TAIL: usize = 500;
const PAGE: i16 = ROWS as i16 - 2;

/// One line the stub agent prints: 72 characters, so that no row wraps.
pub fn numbered(line: u32) -> String {
    format!(
        "line {line:06} {}",
        char::from(b'a' + (line % 26) as u8).to_string().repeat(60)
    )
}

fn number_of(text: &str) -> Option<u32> {
    text.strip_prefix("line ")?.get(..6)?.parse().ok()
}

/// A stretch of output a viewer was told it will not get.
#[derive(Debug, Clone, PartialEq)]
struct Reported {
    after: u64,
    from: u64,
}

/// What a desktop pane has been given: the bytes it feeds its terminal, in order.
#[derive(Default)]
struct Received {
    bytes: Vec<u8>,
    sequence: u64,
    reported: Vec<Reported>,
}

impl Received {
    /// The numbers of the complete lines, in the order they arrived.
    fn numbers(&self) -> Vec<u32> {
        let complete = self
            .bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .unwrap_or(0);
        String::from_utf8_lossy(&self.bytes[..complete])
            .split('\n')
            .filter_map(|line| number_of(line.trim_end_matches('\r')))
            .collect()
    }

    fn ends_with(&self, line: u32) -> bool {
        let end = format!("{}\r\n", numbered(line));
        self.bytes.ends_with(end.as_bytes())
    }

    fn take(&mut self, message: DaemonStreamMessage<'static>) {
        match message {
            DaemonStreamMessage::Output { sequence, data, .. } if sequence > self.sequence => {
                self.bytes.extend_from_slice(&data);
                self.sequence = sequence;
            }
            DaemonStreamMessage::Gap {
                requested_after_sequence,
                available_from_sequence,
                ..
            } => self.reported.push(Reported {
                after: requested_after_sequence,
                from: available_from_sequence,
            }),
            DaemonStreamMessage::Lagged {
                requested_after_sequence,
                available_from_sequence,
                end_sequence,
                history,
                replay_is_delta,
                ..
            } => {
                if replay_is_delta != Some(true) {
                    self.bytes.clear();
                    self.reported.push(Reported {
                        after: requested_after_sequence,
                        from: available_from_sequence,
                    });
                }
                self.bytes.extend_from_slice(&history);
                self.sequence = end_sequence.unwrap_or(self.sequence);
            }
            _ => {}
        }
    }
}

/// Runs of missing numbers between the first and the last line received.
fn holes(numbers: &[u32]) -> Vec<(u32, u32)> {
    numbers
        .windows(2)
        .filter(|pair| pair[1] != pair[0] + 1)
        .map(|pair| (pair[0], pair[1]))
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Screen {
    rows: Vec<String>,
    cursor: (u16, u16),
}

impl Screen {
    fn apply(&mut self, frame: RemoteGridFrame) {
        let (full, cols, rows, cursor, lines) = match frame {
            RemoteGridFrame::Grid {
                cols,
                rows,
                cursor,
                lines,
                ..
            } => (true, cols, rows, cursor, lines),
            RemoteGridFrame::GridDiff {
                cols,
                rows,
                cursor,
                lines,
                ..
            } => (false, cols, rows, cursor, lines),
        };
        assert_eq!(
            (cols, rows),
            (COLS, ROWS),
            "a viewer changed the size of the pane"
        );
        if full {
            self.rows.clear();
        }
        self.rows.resize(usize::from(rows), String::new());
        self.cursor = (cursor.x, cursor.y);
        for line in lines {
            let text: String = line.runs.iter().map(|run| run.text.as_str()).collect();
            self.rows[usize::from(line.index)] = text.trim_end().to_string();
        }
    }

    /// The live bottom after line number `line` and its line break.
    fn is_after(&self, line: u32) -> bool {
        self.cursor == (0, ROWS - 1) && self.rows[usize::from(ROWS) - 2] == numbered(line)
    }

    /// Adds the numbered rows to `tail` and says whether one was new.
    fn add_to(&self, tail: &mut BTreeMap<u32, String>) -> bool {
        let before = tail.len();
        tail.extend(
            self.rows
                .iter()
                .filter_map(|row| Some((number_of(row)?, row.clone()))),
        );
        tail.len() > before
    }
}

/// The newest `TAIL` numbered lines.
fn newest(mut tail: BTreeMap<u32, String>) -> BTreeMap<u32, String> {
    while tail.len() > TAIL {
        tail.pop_first();
    }
    tail
}

/// A pane of a desktop: this machine's, or a proxy of a paired one.
struct Desktop {
    name: &'static str,
    received: watch::Receiver<Received>,
}

impl Desktop {
    fn open(name: &'static str, attached: DaemonAttachment) -> Self {
        assert!(
            attached.gap.is_none(),
            "{name}: a new pane starts without a gap"
        );
        let (sender, received) = watch::channel(Received {
            bytes: attached.history.to_vec(),
            sequence: attached.end_sequence.unwrap_or(0),
            reported: Vec::new(),
        });
        let mut messages = attached.messages;
        tokio::spawn(async move {
            while let Some(message) = messages.recv().await {
                sender.send_modify(|received| received.take(message));
            }
        });
        Self { name, received }
    }

    async fn until(&mut self, line: u32) {
        let what = format!("line {line} on the {} pane", self.name);
        let wait = self.received.wait_for(|received| received.ends_with(line));
        drop(bounded(&what, wait).await.expect("the pane's stream"));
    }

    fn numbers(&self) -> Vec<u32> {
        self.received.borrow().numbers()
    }

    fn reported(&self) -> Vec<Reported> {
        self.received.borrow().reported.clone()
    }

    /// The terminal a pane shows after everything it was given.
    fn show(&self) -> (Screen, BTreeMap<u32, String>) {
        let mut terminal = RemoteTerminalMirror::new(COLS, ROWS).unwrap();
        let mut screen = Screen::default();
        terminal.feed(&self.received.borrow().bytes).unwrap();
        screen.apply(terminal.full_frame().unwrap());
        let live = screen.clone();
        let mut tail = BTreeMap::new();
        while screen.add_to(&mut tail) && tail.len() < TAIL {
            screen.apply(terminal.scroll(-PAGE).unwrap());
        }
        (live, newest(tail))
    }
}

/// A phone's terminal view: the grid frames the owner's gateway draws for it.
struct Phone {
    screen: watch::Receiver<Screen>,
    controls: mpsc::Sender<Value>,
}

impl Phone {
    async fn open(pair: &Pair, session: &str) -> Self {
        let target = format!("/api/v1/terminal/{session}");
        let query = format!("render=grid&cols={COLS}&rows={ROWS}&inputAck=1");
        let url = pair.phone_socket(&target, &query).await;
        let connect = tokio_tungstenite::connect_async(url);
        let (mut socket, _) = bounded("the phone's socket", connect)
            .await
            .expect("phone socket");
        let (sender, screen) = watch::channel(Screen::default());
        let (controls, mut asked) = mpsc::channel::<Value>(1);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    message = socket.next() => {
                        let Some(Ok(message)) = message else { break };
                        let Message::Text(text) = message else { continue };
                        let value: Value = serde_json::from_str(&text).expect("a JSON frame");
                        if matches!(value["type"].as_str(), Some("grid" | "gridDiff")) {
                            let frame = serde_json::from_value(value).expect("a grid frame");
                            sender.send_modify(|screen| screen.apply(frame));
                        }
                    }
                    control = asked.recv() => {
                        let Some(control) = control else { break };
                        if socket.send(Message::Text(control.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self { screen, controls }
    }

    async fn until(&mut self, line: u32) {
        let what = format!("line {line} on the phone");
        let wait = self
            .screen
            .wait_for(|screen| !screen.rows.is_empty() && screen.is_after(line));
        drop(bounded(&what, wait).await.expect("the phone's socket"));
    }

    /// The live screen, then what scrolling up shows.
    async fn show(&mut self) -> (Screen, BTreeMap<u32, String>) {
        let live = self.screen.borrow_and_update().clone();
        let mut tail = BTreeMap::new();
        let mut screen = live.clone();
        while screen.add_to(&mut tail) && tail.len() < TAIL {
            let up = json!({"type": "scroll", "rows": -PAGE});
            self.controls.send(up).await.expect("the phone's socket");
            bounded("the scrolled phone screen", self.screen.changed())
                .await
                .expect("the phone's socket");
            screen = self.screen.borrow_and_update().clone();
        }
        (live, newest(tail))
    }
}

/// Appends one question and its answer to the agent's own transcript.
fn append_turn(pair: &Pair, pane: &Pane, index: u32) {
    let conversation = pane.conversation.as_deref().expect("an agent pane");
    let projects = pair.owner.root.join("home/.claude/projects");
    let file = std::fs::read_dir(projects)
        .unwrap()
        .map(|entry| entry.unwrap().path().join(format!("{conversation}.jsonl")))
        .find(|path| path.is_file())
        .expect("the transcript");
    let mut lines = String::new();
    for (role, text) in [("user", "question"), ("assistant", "answer")] {
        let content = match role {
            "user" => json!(format!("{text} {index}")),
            _ => json!([{"type": "text", "text": format!("{text} {index}")}]),
        };
        let line = json!({"type": role, "uuid": format!("{role}-{index}"),
            "sessionId": conversation, "timestamp": format!("2026-12-31T00:{index:02}:00.000Z"),
            "message": {"id": format!("msg-{role}-{index}"), "role": role, "content": content}});
        lines.push_str(&format!("{line}\n"));
    }
    let mut file = std::fs::OpenOptions::new().append(true).open(file).unwrap();
    file.write_all(lines.as_bytes()).unwrap();
}

/// The turns of an answer as `(id, role, text)`.
fn turns(route: &str, answer: &Value) -> Vec<(String, String, String)> {
    let page = find_object(answer, "turns").unwrap_or_else(|| panic!("{route}: {answer}"));
    assert_eq!(page["availability"], "native", "{route}: {page}");
    let turns = page["turns"].as_array().unwrap().iter();
    turns
        .map(|turn| {
            let id = turn["id"]
                .as_str()
                .unwrap_or_else(|| panic!("{route}: no id in {turn}"));
            let parts = turn["parts"].as_array().unwrap();
            let text = parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect();
            (
                id.to_string(),
                turn["role"].as_str().unwrap().to_string(),
                text,
            )
        })
        .collect()
}

/// The conversation as the desktop of `machine` reads it for its pane `session`.
async fn desktop_turns(
    machine: &crate::harness::Machine,
    session: &str,
    conversation: &str,
) -> Vec<(String, String, String)> {
    let identity = machine
        .request(json!({"type": "referenceChatIdentity"}))
        .await;
    let DaemonResponse::ReferenceChatIdentityOk { identity } = identity else {
        panic!("identity: {identity:?}");
    };
    let answer = machine
        .request(json!({"type": "referenceChat", "request": {
            "kind": "history", "requestId": uuid::Uuid::new_v4(),
            "target": {"target": {"hostId": identity.host_id, "ownerId": identity.owner_id,
                "epoch": identity.epoch, "backendSessionId": session},
                "providerSessionId": conversation},
            "registryId": "claude", "params": {"cursor": null}}}))
        .await;
    let DaemonResponse::ReferenceChatOk { reply } = answer else {
        panic!("history: {answer:?}");
    };
    assert_eq!(reply.status, 200, "{}", reply.body);
    turns("desktop", &json!({"answer": reply.body}))
}

async fn phone_turns(
    pair: &Pair,
    session: &str,
    conversation: &str,
) -> Vec<(String, String, String)> {
    let identity = pair
        .owner
        .request(json!({"type": "referenceChatIdentity"}))
        .await;
    let DaemonResponse::ReferenceChatIdentityOk { identity } = identity else {
        panic!("identity: {identity:?}");
    };
    let (status, body) = pair
        .phone(&format!(
            "/api/v1/reference-chat/{session}/history?ownerId={}&epoch={}&backendSessionId={session}&registryId=claude&providerSessionId={conversation}",
            identity.owner_id, identity.epoch
        ))
        .await;
    assert_eq!(status, 200, "{body}");
    turns("phone", &json!({"answer": body}))
}

/// Every device reads the same turns with the same ids; returns them.
async fn same_conversation(pair: &Pair, pane: &Pane, proxy: &str) -> Vec<(String, String, String)> {
    let conversation = pane.conversation.as_deref().expect("an agent pane");
    let local = desktop_turns(&pair.owner, &pane.session, conversation).await;
    let paired = desktop_turns(&pair.viewer, proxy, conversation).await;
    let phone = phone_turns(pair, &pane.session, conversation).await;
    assert_eq!(
        paired, local,
        "the paired desktop reads another conversation"
    );
    assert_eq!(phone, local, "the phone reads another conversation");
    local
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_m_every_viewer_of_a_session_has_the_same_content() {
    let pair = Pair::start().await;
    let pane = spawn(&pair, "shared", Some(1)).await;
    let pid = process(&pair, &pane).pid;
    let proxy = attach(&pair, &pane.session).await;
    let open = pair.owner.client();
    let open = bounded("the local attach", open.attach(&pane.session, None)).await;
    let mut local = Desktop::open("local", open.expect("attach the session"));
    let open = pair.viewer.client();
    let open = bounded("the paired attach", open.attach(&proxy, None)).await;
    let mut paired = Desktop::open("paired", open.expect("attach the proxy"));
    let mut phone = Phone::open(&pair, &pane.session).await;
    let print = |from: u32, to: u32| pair.stubs.tell(pid, &format!("lines {from} {to}"));

    print(1, 3000);
    local.until(3000).await;
    paired.until(3000).await;
    phone.until(3000).await;
    let early = local.received.borrow().sequence;

    // Less than the ring holds: the paired pane catches up without losing a line.
    pair.cut_route().await;
    print(3001, 5000);
    local.until(5000).await;
    pair.route.cut.send_replace(false);
    paired.until(5000).await;
    assert_eq!(paired.numbers(), (1..=5000).collect::<Vec<_>>());
    assert_eq!(paired.reported(), []);

    // More than the ring holds: the paired pane is told what it will not get.
    let seen = paired.received.borrow().sequence;
    pair.cut_route().await;
    print(5001, 15000);
    local.until(15000).await;
    pair.route.cut.send_replace(false);
    paired.until(15000).await;
    let reported = paired.reported();
    step(&format!("reported to the paired pane: {reported:?}"));
    let lost = holes(&paired.numbers());
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(lost[0].0, 5000, "{lost:?}");
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert_eq!(reported[0].after, seen, "{reported:?}");
    assert!(reported[0].from > seen + 1, "{reported:?}");

    print(15001, 28000);
    local.until(28000).await;
    paired.until(28000).await;
    phone.until(28000).await;

    assert_eq!(local.numbers(), (1..=28000).collect::<Vec<_>>());
    assert_eq!(holes(&paired.numbers()), lost);
    assert_eq!(paired.reported(), reported);
    let expected: BTreeMap<u32, String> = (28001 - TAIL as u32..=28000)
        .map(|line| (line, numbered(line)))
        .collect();
    let shown = local.show();
    assert!(shown.0.is_after(28000), "{:?}", shown.0);
    assert_eq!(shown.1, expected);
    assert_eq!(paired.show(), shown, "the paired pane shows something else");
    assert_eq!(phone.show().await, shown, "the phone shows something else");
    let mut redialed = Phone::open(&pair, &pane.session).await;
    redialed.until(28000).await;
    assert_eq!(
        redialed.show().await,
        shown,
        "a phone that dials again shows something else"
    );

    // A pane of this machine that comes back with an old position is told as well.
    let client = pair.owner.client();
    let old = client.attach(&pane.session, Some(early));
    let old = bounded("an attach from an old position", old)
        .await
        .expect("attach");
    let gap = old.gap.expect("a gap larger than the ring");
    assert_eq!(gap.requested_after_sequence, early);
    assert!(gap.available_from_sequence > early + 1, "{gap:?}");
    let current = local.received.borrow().sequence;
    let live = client.attach(&pane.session, Some(current));
    let live = bounded("an attach from the current position", live)
        .await
        .expect("attach");
    assert!(live.gap.is_none(), "{:?}", live.gap);

    // The conversation behind the same pane.
    append_turn(&pair, &pane, 1);
    let before = same_conversation(&pair, &pane, &proxy).await;
    append_turn(&pair, &pane, 2);
    let after = same_conversation(&pair, &pane, &proxy).await;
    assert_eq!(
        after[..before.len()],
        before[..],
        "an appended turn renamed older ones"
    );
    let added: Vec<_> = after[before.len()..]
        .iter()
        .map(|(_, role, text)| (role.as_str(), text.as_str()))
        .collect();
    assert_eq!(added, [("user", "question 2"), ("assistant", "answer 2")]);
    let ids: std::collections::BTreeSet<_> = after.iter().map(|(id, ..)| id).collect();
    assert_eq!(ids.len(), after.len(), "{after:?}");
}
