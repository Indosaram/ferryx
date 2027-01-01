//! The content half of the device continuity plan: every viewer of one session ends with the same
//! screen and the same conversation, and no viewer misses output without being told.
//!
//! What a viewer can scroll back to differs by design, and only in how far up it begins:
//! - a pane of this machine keeps everything since it was opened (50,000 lines);
//! - a paired pane keeps everything too, until a cut costs it output. Then it starts again with what
//!   the owner still has: at most the newest 5,000 lines, and of those what the 512 KiB ring holds;
//! - a phone sees the owner's own copy of the screen, which keeps 2,000 lines and more.
//! Everything from there down to the cursor has to be the same, line by line.

use crate::harness::{bounded, step, Pair, WAIT};
use crate::scenarios::{attach, find_object, process, spawn, Pane};
use ferryx_core::ring_buffer::ReplayGap;
use ferryx_daemon::daemon::client::DaemonClient;
use ferryx_daemon::daemon::protocol::{DaemonResponse, DaemonStreamMessage};
use ferryx_daemon_client::daemon::client::DaemonAttachment;
use ferryx_reference_chat::mirror::RemoteTerminalMirror;
use ferryx_reference_chat::protocol::RemoteGridFrame;
use ferryx_terminal_types::session::HISTORY_REBUILT;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

const COLS: u16 = 80;
const ROWS: u16 = 24;
const PAGE: i16 = ROWS as i16 - 2;
/// The owner keeps this much of a session's newest output to continue a viewer's stream from.
const RING: usize = 512 * 1024;
/// The owner keeps this many of a session's newest lines to start a viewer over with.
const RETAINED_LINES: u32 = 5_000;
/// The owner's copy of a screen keeps at least this many lines above it, and never three times as many.
const MIRRORED_LINES: usize = 2_000;
/// Part of every notice that output is missing, whoever writes it.
const NOTICE: &str = "some terminal output was missed";
/// What a desktop's terminal (`surface_host.rs`) is fed when its stream reports a gap.
const PANE_NOTICE: &str = "\x18\x1b\\\x1b[0m\r\n\x1b[33m[Ferryx: output stream gap — some terminal output was missed]\x1b[0m\r\n";

/// One line the stub agent prints: 72 characters, so that no row wraps.
pub fn numbered(line: u32) -> String {
    format!(
        "line {line:06} {}",
        char::from(b'a' + (line % 26) as u8).to_string().repeat(60)
    )
}

/// The same line as a colourful program prints it: some 480 bytes for its 72 characters.
pub fn coloured(line: u32) -> String {
    format!("{}{}", "\x1b[38;2;1;2;3m".repeat(26), numbered(line))
}

fn number_of(text: &str) -> Option<u32> {
    // Colours may stand in front.
    let (_, rest) = text.split_once("line ")?;
    rest.get(..6)?.parse().ok()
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
    /// Where the bytes of each message end, with its sequence.
    ends: Vec<(u64, usize)>,
}

impl Received {
    fn ends_with(&self, line: u32) -> bool {
        let end = format!("{}\r\n", numbered(line));
        self.bytes.ends_with(end.as_bytes())
    }

    /// The output from `sequence` on, to the start of the message that carried it.
    fn since(&self, sequence: u64) -> &[u8] {
        let first = self.ends.partition_point(|(end, _)| *end < sequence);
        let start = first.checked_sub(1).map_or(0, |before| self.ends[before].1);
        &self.bytes[start..]
    }

    fn take(&mut self, message: DaemonStreamMessage<'static>) {
        match message {
            DaemonStreamMessage::Output { sequence, data, .. } if sequence > self.sequence => {
                self.bytes.extend_from_slice(&data);
                self.sequence = sequence;
                self.ends.push((sequence, self.bytes.len()));
            }
            DaemonStreamMessage::Gap {
                requested_after_sequence,
                available_from_sequence,
                ..
            } => {
                self.bytes.extend_from_slice(PANE_NOTICE.as_bytes());
                self.reported.push(Reported {
                    after: requested_after_sequence,
                    from: available_from_sequence,
                });
            }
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

/// The numbers of the complete lines in `bytes`, in their order. A line ends at its line break or at
/// an escape sequence: a repaint moves the cursor from its history to its screen with one. Only a line
/// with its whole text counts.
fn numbers(bytes: &[u8]) -> Vec<u32> {
    let complete = bytes.iter().rposition(|byte| *byte == b'\n').unwrap_or(0);
    String::from_utf8_lossy(&bytes[..complete])
        .split(['\n', '\x1b'])
        .filter_map(|text| {
            let text = text.trim_end_matches('\r');
            number_of(text).filter(|line| text.ends_with(&numbered(*line)))
        })
        .collect()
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
}

/// All a person sees in a terminal who scrolls up from the bottom to the very top.
#[derive(Debug, Default, PartialEq)]
struct Shown {
    live: Screen,
    lines: BTreeMap<u32, String>,
    /// The line below each notice that output is missing.
    notices: BTreeSet<u32>,
}

impl Shown {
    fn add(&mut self, screen: &Screen) {
        for (at, row) in screen.rows.iter().enumerate() {
            if let Some(number) = number_of(row) {
                self.lines.insert(number, row.clone());
            } else if row.contains(NOTICE) {
                // Pages overlap, so the line is on this one or on the one before.
                self.notices
                    .extend(screen.rows[at..].iter().find_map(|row| number_of(row)));
            }
        }
    }

    /// The first line it reaches; every line from there to `last` has to be there, and right.
    fn first(&self, who: &str, last: u32) -> u32 {
        assert!(self.live.is_after(last), "{who}: {:?}", self.live);
        let first = *self.lines.keys().next().expect("a numbered line");
        let expected: BTreeMap<_, _> = (first..=last).map(|line| (line, numbered(line))).collect();
        let wrong = expected
            .iter()
            .find(|(line, text)| self.lines.get(line) != Some(text));
        assert_eq!(wrong, None, "{who} shows lines {first} to {last} otherwise");
        assert_eq!(self.lines.len(), expected.len(), "{who} shows later lines");
        first
    }
}

/// A pane of a desktop: this machine's, or a proxy of a paired one.
struct Desktop {
    name: &'static str,
    received: watch::Receiver<Received>,
}

impl Desktop {
    async fn attach(name: &'static str, client: &DaemonClient, session: &str) -> Self {
        let attached = bounded(name, client.attach(session, None)).await;
        Self::open(name, attached.expect("attach"))
    }

    fn open(name: &'static str, attached: DaemonAttachment) -> Self {
        assert!(
            attached.gap.is_none(),
            "{name}: a new pane starts without a gap"
        );
        let (sender, received) = watch::channel(Received {
            bytes: attached.history.to_vec(),
            sequence: attached.end_sequence.unwrap_or(0),
            reported: Vec::new(),
            ends: vec![(attached.end_sequence.unwrap_or(0), attached.history.len())],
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
        numbers(&self.received.borrow().bytes)
    }

    fn reported(&self) -> Vec<Reported> {
        self.received.borrow().reported.clone()
    }

    /// Asks for the older history as a person does who scrolls to the top, and waits for it.
    async fn load_older(&mut self, client: &DaemonClient, proxy: &str) {
        let rebuilt = |received: &Received| {
            memchr::memmem::find_iter(&received.bytes, HISTORY_REBUILT).count()
        };
        let before = rebuilt(&self.received.borrow());
        let asked = client.paired_load_history(proxy.to_string());
        bounded("the older history to be asked for", asked)
            .await
            .expect("load the older history");
        let wait = self
            .received
            .wait_for(|received| rebuilt(received) > before);
        bounded("the older history", wait)
            .await
            .expect("the pane's stream");
    }

    /// The terminal a pane shows after everything it was given.
    fn show(&self) -> Shown {
        let mut terminal = RemoteTerminalMirror::new(COLS, ROWS).unwrap();
        let mut screen = Screen::default();
        terminal.feed(&self.received.borrow().bytes).unwrap();
        screen.apply(terminal.full_frame().unwrap());
        let mut shown = Shown {
            live: screen.clone(),
            ..Shown::default()
        };
        loop {
            shown.add(&screen);
            let below = screen.clone();
            screen.apply(terminal.scroll(-PAGE).unwrap());
            if screen.rows == below.rows {
                return shown;
            }
        }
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

    async fn show(&mut self) -> Shown {
        let mut screen = self.screen.borrow_and_update().clone();
        let mut shown = Shown {
            live: screen.clone(),
            ..Shown::default()
        };
        loop {
            shown.add(&screen);
            let up = json!({"type": "scroll", "rows": -PAGE});
            self.controls.send(up).await.expect("the phone's socket");
            tokio::time::timeout(WAIT, self.screen.changed())
                .await
                .expect("timed out waiting for the scrolled phone screen")
                .expect("the phone's socket");
            let above = self.screen.borrow_and_update().clone();
            if above.rows == screen.rows {
                return shown;
            }
            screen = above;
        }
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

/// One session on the owner, with a pane there and a paired one on the second machine.
struct Session {
    pair: Pair,
    pane: Pane,
    pid: u64,
    proxy: String,
    local: Desktop,
    paired: Desktop,
}

impl Session {
    async fn start() -> Self {
        let pair = Pair::start().await;
        let pane = spawn(&pair, "shared", Some(1)).await;
        let pid = process(&pair, &pane).pid;
        let proxy = attach(&pair, &pane.session).await;
        let local = Desktop::attach("local", &pair.owner.client(), &pane.session).await;
        let paired = Desktop::attach("paired", &pair.viewer.client(), &proxy).await;
        Self {
            pair,
            pane,
            pid,
            proxy,
            local,
            paired,
        }
    }

    /// Prints with `command`; both panes have it all afterwards.
    async fn print(&mut self, command: &str, from: u32, to: u32) {
        let line = format!("{command} {from} {to}");
        self.pair.stubs.tell(self.pid, &line);
        self.local.until(to).await;
        self.paired.until(to).await;
    }

    /// The same while the paired pane is cut off. Says what it lost and was told.
    async fn print_unseen(&mut self, command: &str, from: u32, to: u32) -> Cut {
        let told = self.paired.reported().len();
        let seen = self.local.received.borrow().sequence;
        self.pair.cut_route().await;
        let line = format!("{command} {from} {to}");
        self.pair.stubs.tell(self.pid, &line);
        self.local.until(to).await;
        let client = self.pair.owner.client();
        let owner = client.attach(&self.pane.session, Some(seen));
        let owner = bounded("an attach from before the cut", owner)
            .await
            .expect("attach");
        self.pair.route.cut.send_replace(false);
        self.paired.until(to).await;
        let arrived = numbers(&self.paired.received.borrow().bytes);
        let cut = Cut {
            first: *arrived
                .iter()
                .rev()
                .zip((from..=to).rev())
                .take_while(|(line, expected)| *line == expected)
                .last()
                .expect("the newest line")
                .0,
            reported: self.paired.reported()[told..].to_vec(),
            seen,
            owner: owner.gap,
            kept: numbers(&owner.history),
        };
        let received = self.local.received.borrow();
        step(&format!(
            "{line}: {} bytes unseen, paired pane continues at {}, told {:?}; owner {:?}, which keeps {} bytes of it, and lines {:?} to {:?}",
            received.since(seen + 1).len(),
            cut.first,
            cut.reported,
            cut.owner,
            cut.owner
                .as_ref()
                .map_or(0, |gap| received.since(gap.available_from_sequence).len()),
            cut.kept.first(),
            cut.kept.last(),
        ));
        drop(received);
        cut
    }
}

/// What a paired pane missed while it was cut off.
struct Cut {
    /// The first line it got afterwards that has all later ones behind it.
    first: u32,
    reported: Vec<Reported>,
    /// The position before the cut, what the owner answers to a pane of its own that comes back
    /// with it, and the lines it sends along.
    seen: u64,
    owner: Option<ReplayGap>,
    kept: Vec<u32>,
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_m_every_viewer_of_a_session_has_the_same_content() {
    let mut session = Session::start().await;
    let mut phone = Phone::open(&session.pair, &session.pane.session).await;
    session.print("lines", 1, 3000).await;
    phone.until(3000).await;

    // Less than the owner keeps: the paired pane catches up without losing a line.
    let small = session.print_unseen("lines", 3001, 5000).await;
    assert_eq!((small.first, &small.reported[..]), (3001, &[][..]));
    assert_eq!(small.owner, None);
    assert_eq!(session.paired.numbers(), (1..=5000).collect::<Vec<_>>());

    // More than it keeps: one hole, and one report of it.
    let big = session.print_unseen("lines", 5001, 15000).await;
    let lost = holes(&session.paired.numbers());
    assert_eq!(lost, [(5000, big.first)]);
    assert_eq!(big.reported.len(), 1, "{:?}", big.reported);

    session.print("lines", 15001, 28000).await;
    phone.until(28000).await;
    assert_eq!(session.local.numbers(), (1..=28000).collect::<Vec<_>>());
    assert_eq!(holes(&session.paired.numbers()), lost);
    assert_eq!(session.paired.reported(), big.reported);

    // From the top of each viewer's scrollback down to the cursor.
    let local = session.local.show();
    assert_eq!(local.first("the local pane", 28000), 1);
    let paired = session.paired.show();
    assert_eq!(paired.first("the paired pane", 28000), big.first);
    assert_eq!(paired.live, local.live);
    let mut redialed = Phone::open(&session.pair, &session.pane.session).await;
    redialed.until(28000).await;
    for (who, phone) in [
        ("the phone", &mut phone),
        ("a redialed phone", &mut redialed),
    ] {
        let shown = phone.show().await;
        let lines = (28001 - shown.first(who, 28000)) as usize;
        step(&format!("{who} scrolls back {lines} lines"));
        assert!(
            (MIRRORED_LINES..3 * MIRRORED_LINES).contains(&lines),
            "{lines}"
        );
        assert_eq!(shown.live, local.live, "{who}");
    }

    // A pane that comes back with the current position continues without a gap.
    let current = session.local.received.borrow().sequence;
    let client = session.pair.owner.client();
    let live = client.attach(&session.pane.session, Some(current));
    let live = bounded("an attach from the current position", live)
        .await
        .expect("attach");
    assert!(live.gap.is_none(), "{:?}", live.gap);
}

/// The conversation behind a pane, through the routes of the owner's desktop, of a paired desktop and
/// of a phone. All three end in the owner's one reader of the agent's file, so this covers routing,
/// rights, forwarding and that ids stay the same when the file grows; it does not compare two readers,
/// and neither paging nor how a client merges or draws the turns.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_m_every_route_reads_the_same_conversation() {
    let Session {
        pair, pane, proxy, ..
    } = Session::start().await;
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
    let ids: BTreeSet<_> = after.iter().map(|(id, ..)| id).collect();
    assert_eq!(ids.len(), after.len(), "{after:?}");
}

/// 444 KB of short lines: the ring still has them all, but a pane this far behind is started over with
/// the newest lines the owner retains.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_m_a_pane_more_lines_behind_than_are_retained_is_told_what_it_lost() {
    let mut session = Session::start().await;
    session.print("lines", 1, 3000).await;
    let cut = session.print_unseen("lines", 3001, 9000).await;
    assert_told(&session, &cut, 9000);
    let received = session.local.received.borrow();
    assert!(received.since(cut.seen + 1).len() < RING);
}

/// Fewer lines than are retained, but coloured, and so more bytes than the ring holds. The gap comes from
/// the ring, and the retained lines fill it: the stream reports it, and the pane has every line.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_m_a_pane_more_bytes_behind_than_the_ring_holds_is_told_what_it_lost() {
    let mut session = Session::start().await;
    session.print("coloured", 1, 500).await;
    let cut = session.print_unseen("coloured", 501, 2500).await;
    assert_eq!(cut.first, 501);
    assert_eq!(cut.reported.len(), 1, "{:?}", cut.reported);
    let gap = cut.owner.clone().expect("a gap larger than the ring");
    let received = session.local.received.borrow();
    let kept = received.since(gap.available_from_sequence).len();
    // To the message, which carries at most 32 KiB.
    assert!((RING * 3 / 4..RING + 32 * 1024).contains(&kept), "{kept}");
    drop(received);
    let shown = session.paired.show();
    assert_eq!(shown.first("the paired pane", 2500), 1);
}

/// The paired pane was told once, and goes on with the newest lines the owner has up to `last`: no
/// more than it retains, and no fewer than follow the gap it reports.
fn assert_told(session: &Session, cut: &Cut, last: u32) {
    let gap = cut.owner.as_ref().expect("the owner reports a gap");
    assert_eq!(gap.requested_after_sequence, cut.seen);
    assert_eq!(cut.reported.len(), 1, "{:?}", cut.reported);
    assert_eq!(holes(&cut.kept), []);
    assert_eq!(cut.kept.last(), Some(&last));
    let received = session.local.received.borrow();
    let from = numbers(received.since(gap.available_from_sequence))[0];
    assert!(from > numbers(received.since(cut.seen + 1))[0], "{from}");
    assert!(
        (last - RETAINED_LINES + 1..=from).contains(&cut.first),
        "{} {from}",
        cut.first
    );
}

/// The person at the pane, not only its stream, is told: right above the oldest line the pane still has.
/// The coloured output is all there again, as the owner retains it, and then nothing says otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_m_a_pane_that_missed_output_says_so_on_screen() {
    for (command, seen, last, misses) in
        [("lines", 3000, 9000, true), ("coloured", 500, 2500, false)]
    {
        let mut session = Session::start().await;
        session.print(command, 1, seen).await;
        session.print_unseen(command, seen + 1, last).await;
        let shown = session.paired.show();
        let first = shown.first("the paired pane", last);
        step(&format!(
            "{command}: shows lines from {first}, notices above {:?}",
            shown.notices
        ));
        let notices = if misses {
            assert!(first > seen + 1, "{command}: nothing was missed");
            BTreeSet::from([first])
        } else {
            assert_eq!(first, 1, "{command}: a line is missing");
            BTreeSet::new()
        };
        assert_eq!(shown.notices, notices, "{command}");
    }
}

/// A pane that was started over with less than the owner retains gets the rest when the person scrolls
/// up. Output is missing above that too, so the notice has to be there still.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_m_a_pane_that_missed_output_still_says_so_after_scrolling_up() {
    let mut session = Session::start().await;
    session.print("coloured", 1, 500).await;
    session.print_unseen("coloured", 501, 9000).await;
    let before = session.paired.show().first("the paired pane", 9000);
    let client = session.pair.viewer.client();
    session.paired.load_older(&client, &session.proxy).await;
    let shown = session.paired.show();
    let first = shown.first("the paired pane", 9000);
    step(&format!(
        "lines from {before}, then from {first}, notices above {:?}",
        shown.notices
    ));
    assert!(first < before, "no older line came");
    assert!(first > 501, "nothing was missed");
    assert_eq!(shown.notices, BTreeSet::from([first]));
}

/// A session that stays with the previous daemon after a handover, and a phone on the new one, which
/// falls behind it: what the phone shows at the end, and the live screen of a pane that missed nothing.
#[cfg(unix)]
async fn lagged_phone() -> (Shown, Screen) {
    let mut pair = Pair::start_with(&[("FERRYX_HANDOVER_V5", "0")]).await;
    let pane = spawn(&pair, "shared", Some(1)).await;
    let pid = process(&pair, &pane).pid;
    let previous = pair.handover_owner_keeping_sessions().await;
    let mut local = Desktop::attach("previous daemon's", &previous, &pane.session).await;
    let mut phone = Phone::open(&pair, &pane.session).await;
    pair.stubs.tell(pid, "lines 1 1000");
    local.until(1000).await;
    phone.until(1000).await;

    // The new daemon reads nothing while the previous one goes on.
    pair.owner.pause();
    pair.stubs.tell(pid, "lines 1001 100000");
    local.until(100000).await;
    pair.owner.resume();
    pair.stubs.tell(pid, "lines 100001 100100");
    local.until(100100).await;
    phone.until(100100).await;
    (phone.show().await, local.show().live)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn scenario_m_a_phone_that_lags_behind_a_handover_catches_up() {
    let (shown, live) = lagged_phone().await;
    assert_eq!(shown.live, live);
    let first = shown.first("the phone", 100100);
    step(&format!("the phone shows lines from {first}"));
    assert!(first > 1001, "nothing was missed");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn scenario_m_a_phone_that_lags_behind_a_handover_says_so_on_screen() {
    let (shown, _) = lagged_phone().await;
    let first = shown.first("the phone", 100100);
    assert_eq!(shown.notices, BTreeSet::from([first]));
}
