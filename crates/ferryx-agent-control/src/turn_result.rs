//! The result of one delivered message: the durable request record and the rules that match it
//! to a turn of the provider's transcript.
//!
//! Transcripts are parsed by the reference-chat readers; this module only looks at the turns they
//! return. Every rule prefers [`TurnResult::Unknown`] over a reply that may belong to another
//! message: the request's user turn must be the only one stamped at or after the moment it was
//! typed, and only the agent's own record of the turn's end makes it finished.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use ferryx_agent_control_proto::{
    classify_exit_without_report, ChildExitContext, TurnResult, MAX_TURN_RESULT_MESSAGE_CHARS,
    MAX_TURN_RESULT_TEXT_CHARS, TURN_RESULT_AGENT_EXITED_CODE,
};
use ferryx_hub_proto::silence::is_explicit_silence;
use ferryx_remote_chat::types::{
    ReferenceNativeHistoryKind, ReferencePart, ReferenceTextPhase, ReferenceTurn, ReferenceTurnRole,
};

use crate::events::AgentObservation;
use crate::{AgentControlState, AgentStateSource};

/// The most records one store keeps; settled ones are dropped first, oldest first.
const MAX_RECORDS: usize = 512;

/// How claude records an interrupted turn: a user row that opens with this.
pub const CLAUDE_INTERRUPT_MARKER: &str = "[Request interrupted by user";

/// How the newest turn of a transcript closed, by the agent's own record of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEnd {
    Completed,
    Interrupted,
    Open,
}

/// What was true of the pane when the message was typed, and the turn edges seen since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TypedTurn {
    /// The observer run `cursor` belongs to.
    pub instance: String,
    pub cursor: u64,
    /// Where the conversation stood before the first byte: the message's own user turn is the
    /// first one typed after it. Read from the transcript, so no two clocks are compared.
    #[serde(default)]
    pub anchor: TurnAnchor,
    /// The input step reported that the bytes went out (or may have). Until then the record is
    /// only prepared.
    pub confirmed: bool,
    /// A turn was already running, so the next reply may answer an earlier message.
    pub busy: bool,
    /// The conversation the message went to; bound from the transcript when the pane named none.
    pub conversation_id: Option<String>,
    /// The transcript the provider named, so it can still be read after the pane is gone.
    pub transcript_path: Option<String>,
    /// The agent's own hook or extension reported a running turn after the message was typed.
    pub started: bool,
    /// The same source reported that turn's end.
    pub ended: bool,
    /// Stop reached the pane while this turn ran. It ends as stopped, never with an answer, but
    /// only once the pane stopped working: the interrupt key alone does not end a turn whose
    /// agent goes on (a command it moved to the background).
    #[serde(default)]
    pub stopped: bool,
}

impl TypedTurn {
    /// Applies the provider's readings of this session. Screen-derived readings are ignored: a
    /// quiet screen never ends a turn. Returns whether anything changed.
    pub fn note_readings<'a>(
        &mut self,
        session_id: &str,
        instance: &str,
        readings: impl IntoIterator<Item = &'a AgentObservation>,
    ) -> bool {
        let before = (self.started, self.ended);
        for reading in readings {
            if reading.session_id != session_id
                || reading.state_source != AgentStateSource::Provider
                || (self.instance == instance && reading.sequence <= self.cursor)
            {
                continue;
            }
            match reading.state {
                AgentControlState::Working | AgentControlState::Blocked => self.started = true,
                AgentControlState::Idle if self.started => self.ended = true,
                _ => {}
            }
        }
        before != (self.started, self.ended)
    }
}

/// One delivered (or queued) message, keyed by its request id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRecord {
    pub request_id: String,
    pub session_id: String,
    /// The registry agent whose transcript reader resolves the store.
    pub agent: String,
    pub text: String,
    /// The daemon run that recorded the request.
    pub recorded_by: String,
    pub typed: Option<TypedTurn>,
    pub settled: Option<TurnResult>,
    /// Another request id this record answers to.
    #[serde(default)]
    pub alias: Option<String>,
    /// Subscribers were told of the settled result.
    #[serde(default)]
    pub published: bool,
    pub created_at_ms: u64,
}

/// What the transcript shows of one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocatedTurn {
    /// The message's user turn is not written yet.
    NotWritten,
    /// The turn is there without a closing answer; `at_ms` stamps the message's own row.
    Open { at_ms: u64 },
    Answer {
        text: String,
        truncated: bool,
        at_ms: u64,
        /// [`turn_usage`] of the answer's rows.
        usage: Option<u64>,
    },
    /// No turn can be attributed to this message.
    Uncertain,
}

/// Where a conversation stood before a message was typed: the newest message anybody had typed
/// in it, by its own transcript stamp and text (an identity, never compared as a time).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum TurnAnchor {
    /// The conversation could not be read before typing (or was recorded by an older build):
    /// no turn can be attributed to the message.
    #[default]
    Unread,
    /// Nobody had typed anything in the conversation yet.
    Empty,
    /// The newest typed message before this one.
    After { started_at: String, text: String },
}

impl TurnAnchor {
    /// The anchor of `turns`, the newest page of a conversation read before typing. `has_more`
    /// says older turns exist before the page.
    pub fn of(turns: &[ReferenceTurn], has_more: bool) -> Self {
        match turns.iter().rev().find(|turn| typed_by_a_user(turn)) {
            Some(turn) => match &turn.started_at {
                Some(started_at) => Self::After {
                    started_at: started_at.clone(),
                    text: normalize(&user_text(turn)),
                },
                // An unstamped turn cannot be told from a later one with the same text.
                None => Self::Unread,
            },
            None if has_more => Self::Unread,
            None => Self::Empty,
        }
    }

    /// Positions in `users` (indices of typed turns in `turns`) after the anchor, or `None`
    /// when the page cannot say which turns came after it.
    fn later<'a>(
        &self,
        turns: &[ReferenceTurn],
        users: &'a [usize],
        has_more: bool,
    ) -> Option<&'a [usize]> {
        match self {
            Self::Unread => None,
            // Turns dropped off the page may have come after an empty conversation.
            Self::Empty => (!has_more).then_some(users),
            Self::After { started_at, text } => {
                let position = users.iter().rposition(|index| {
                    let turn = &turns[*index];
                    turn.started_at.as_deref() == Some(started_at.as_str())
                        && normalize(&user_text(turn)) == *text
                })?;
                Some(&users[position + 1..])
            }
        }
    }
}

/// Whether `written`, a user turn of the transcript, is the message `sent`. A mention of a
/// staged file (`@name`) may be rewritten by the agent into a path or an attachment, so it may
/// differ; every other word must be there, in order.
fn same_message(sent: &str, written: &str) -> bool {
    if normalize(sent) == normalize(written) {
        return true;
    }
    let words: Vec<&str> = sent.split_whitespace().collect();
    if !words.iter().any(|word| word.starts_with('@')) {
        return false;
    }
    let mut kept = words
        .iter()
        .filter(|word| !word.starts_with('@'))
        .peekable();
    if kept.peek().is_none() {
        return false;
    }
    let mut written = written.split_whitespace();
    kept.all(|word| written.any(|candidate| candidate == *word))
}

/// Finds `sent` in `turns`, the newest page of its conversation: the one message typed after
/// `anchor`. `has_more` says older turns exist before the page.
pub fn locate_turn(
    anchor: &TurnAnchor,
    sent: &str,
    turns: &[ReferenceTurn],
    has_more: bool,
) -> LocatedTurn {
    let users: Vec<usize> = (0..turns.len())
        .filter(|index| typed_by_a_user(&turns[*index]))
        .collect();
    let Some(later) = anchor.later(turns, &users, has_more) else {
        return LocatedTurn::Uncertain;
    };
    let Some(&index) = later.first() else {
        return LocatedTurn::NotWritten;
    };
    // Any other message typed since, or one that is not this message, means the reply may not be
    // this message's.
    let Some(at_ms) = stamp_ms(&turns[index]) else {
        return LocatedTurn::Uncertain;
    };
    if later.len() != 1 || !same_message(sent, &user_text(&turns[index])) {
        return LocatedTurn::Uncertain;
    }
    let compacted = turns[index + 1..].iter().any(|turn| {
        turn.parts
            .iter()
            .any(|part| matches!(part, ReferencePart::Compact { .. }))
    });
    if compacted {
        return LocatedTurn::Uncertain;
    }
    // A runtime notice can wake the agent after it answered: the answer is the one before it.
    let mut answer = None;
    let mut newest: Option<(usize, &ReferenceTurn)> = None;
    for (offset, turn) in turns[index + 1..].iter().enumerate() {
        match turn.role {
            ReferenceTurnRole::Assistant => newest = Some((index + 1 + offset, turn)),
            // Claude's interrupt marker is a user row, not a runtime notice.
            ReferenceTurnRole::User if is_interrupt_marker(turn) => {}
            _ => {
                answer = newest
                    .take()
                    .and_then(|(at, turn)| closing_answer(turn).map(|text| (at, text)));
                if answer.is_some() {
                    break;
                }
            }
        }
    }
    let answer = answer
        .or_else(|| newest.and_then(|(at, turn)| closing_answer(turn).map(|text| (at, text))));
    match answer {
        Some((at, text)) => {
            let truncated = text.chars().count() > MAX_TURN_RESULT_TEXT_CHARS;
            LocatedTurn::Answer {
                text: truncate_chars(&text, MAX_TURN_RESULT_TEXT_CHARS),
                truncated,
                at_ms,
                usage: turn_usage(&turns[index + 1..=at]),
            }
        }
        None => LocatedTurn::Open { at_ms },
    }
}

/// Total tokens the agent spent on one turn: every model call its answer rows record (input,
/// output and cache), summed. `None` when any of them records none: unknown, never zero.
fn turn_usage(rows: &[ReferenceTurn]) -> Option<u64> {
    let mut total = 0u64;
    let mut calls = 0usize;
    for row in rows
        .iter()
        .filter(|row| row.role == ReferenceTurnRole::Assistant)
    {
        let usage = row.meta.as_ref()?.usage.as_ref()?;
        total = [
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
        ]
        .into_iter()
        .flatten()
        .fold(total, u64::saturating_add);
        calls += 1;
    }
    (calls > 0).then_some(total)
}

/// A turn somebody typed. Runtime notices and task results sit in the user's seat without text.
fn typed_by_a_user(turn: &ReferenceTurn) -> bool {
    turn.role == ReferenceTurnRole::User
        && !is_interrupt_marker(turn)
        && turn
            .parts
            .iter()
            .any(|part| matches!(part, ReferencePart::Text { .. }))
}

fn is_interrupt_marker(turn: &ReferenceTurn) -> bool {
    turn.role == ReferenceTurnRole::User && user_text(turn).starts_with(CLAUDE_INTERRUPT_MARKER)
}

fn stamp_ms(turn: &ReferenceTurn) -> Option<u64> {
    let at = OffsetDateTime::parse(turn.started_at.as_deref()?, &Rfc3339).ok()?;
    u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()
}

/// The prose a turn ends with. A turn that ends in a tool call or reasoning has no answer yet.
fn closing_answer(turn: &ReferenceTurn) -> Option<String> {
    let mut texts: Vec<&str> = turn
        .parts
        .iter()
        .rev()
        .filter(|part| !matches!(part, ReferencePart::Skill { .. }))
        .map_while(|part| match part {
            ReferencePart::Text { text, phase, .. }
                if *phase != Some(ReferenceTextPhase::Commentary) =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    texts.reverse();
    let answer = texts.join("\n");
    (!answer.trim().is_empty()).then_some(answer)
}

fn user_text(turn: &ReferenceTurn) -> String {
    turn.parts
        .iter()
        .filter_map(|part| match part {
            ReferencePart::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    raw.chars().take(max_chars).collect()
}

/// The result of a message whose agent exited before its turn closed.
pub fn exit_result(instruction_confirmed: bool, exited_mid_turn: bool) -> TurnResult {
    let reason = classify_exit_without_report(&ChildExitContext {
        instruction_confirmed,
        delivery_code: None,
        exit_code: None,
        terminated_by_signal: false,
        exited_mid_turn,
    });
    TurnResult::Failed {
        code: TURN_RESULT_AGENT_EXITED_CODE.to_string(),
        message: format!("the agent exited before the turn closed ({reason})"),
    }
}

/// What the owning daemon knows about a typed message right now.
#[derive(Debug, Clone, Default)]
pub struct TurnEvidence<'a> {
    /// The newest transcript page and whether older turns exist; `None` when it cannot be read.
    pub page: Option<(&'a [ReferenceTurn], bool)>,
    /// The conversation the pane runs now, when its agent names one.
    pub conversation_id: Option<&'a str>,
    /// How the transcript says its newest turn closed.
    pub end: Option<TurnEnd>,
    /// Code and message of the failure record that closes the newest turn.
    pub fault: Option<(&'a str, &'a str)>,
    /// The fault closes its turn even if no hook reported the end.
    pub fault_is_final: bool,
    /// The pane reads working or blocked now.
    pub working: bool,
    /// The message is a command the agent runs itself (Claude's `/name`), which may write no
    /// turn of its own.
    pub slash_command: bool,
    pub agent_gone: bool,
    /// The transcript's records as [`work_entries`] reads them; `None` for an agent whose
    /// transcript records no background work.
    pub work: Option<&'a [WorkEntry]>,
    /// Now, on the clock the transcript's stamps use (epoch ms).
    pub now_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnVerdict {
    /// The outcome can no longer change.
    Settle(TurnResult),
    /// The answer for now.
    Pending(TurnResult),
}

pub fn judge_turn(sent: &str, typed: &TypedTurn, evidence: &TurnEvidence<'_>) -> TurnVerdict {
    // Turn reports of a message typed into a running turn may belong to that turn.
    let ended = typed.ended && !typed.busy;
    let exited = || TurnVerdict::Settle(exit_result(typed.confirmed, !ended));
    let unknown = || TurnVerdict::Settle(TurnResult::unknown());
    // Nothing later can make an unattributable turn attributable once it has ended.
    if typed.stopped {
        return if typed.ended || !evidence.working || evidence.agent_gone {
            TurnVerdict::Settle(TurnResult::Stopped)
        } else {
            TurnVerdict::Pending(TurnResult::Running)
        };
    }
    let unattributable = || {
        if ended {
            unknown()
        } else if evidence.agent_gone {
            exited()
        } else {
            TurnVerdict::Pending(TurnResult::unknown())
        }
    };
    if let (Some(then), Some(now)) = (typed.conversation_id.as_deref(), evidence.conversation_id) {
        if then != now {
            return unknown();
        }
    }
    let located = evidence
        .page
        .map(|(turns, has_more)| locate_turn(&typed.anchor, sent, turns, has_more));
    if located == Some(LocatedTurn::Uncertain) {
        return unattributable();
    }
    // A command the agent ran itself wrote no message: once its turn is over, nothing will.
    if evidence.slash_command
        && matches!(located, None | Some(LocatedTurn::NotWritten))
        && (ended || !evidence.working || evidence.agent_gone)
    {
        return TurnVerdict::Settle(TurnResult::Unknown {
            reason: Some(SLASH_COMMAND.to_string()),
        });
    }
    // Input from anyone else since the anchor is a message of its own in the transcript (then
    // the page is uncertain above) or changed this one's text (then it is not this message), so
    // nothing outside the transcript is consulted.
    let row_seen = matches!(
        located,
        Some(LocatedTurn::Open { .. } | LocatedTurn::Answer { .. })
    );
    if row_seen {
        if evidence.end == Some(TurnEnd::Interrupted) {
            return TurnVerdict::Settle(TurnResult::Stopped);
        }
        if let Some((code, message)) = evidence.fault {
            if ended || evidence.fault_is_final || evidence.agent_gone {
                return TurnVerdict::Settle(TurnResult::Failed {
                    code: code.to_string(),
                    message: truncate_chars(message, MAX_TURN_RESULT_MESSAGE_CHARS),
                });
            }
        }
    }
    if let Some(LocatedTurn::Answer {
        text,
        truncated,
        usage,
        at_ms,
    }) = located
    {
        let closed = ended || !evidence.working || evidence.agent_gone;
        if evidence.end == Some(TurnEnd::Completed) && closed {
            let reply = evidence.work.map_or(OwnReply::Today, |work| {
                own_reply(work, at_ms, evidence.now_ms)
            });
            let finished = |own: OwnText| {
                TurnVerdict::Settle(TurnResult::Finished {
                    text: own.text,
                    truncated: own.truncated,
                    usage,
                })
            };
            return match reply {
                OwnReply::Today => TurnVerdict::Settle(TurnResult::Finished {
                    text,
                    truncated,
                    usage,
                }),
                OwnReply::Reply(own) | OwnReply::Lapsed(Some(own)) => finished(own),
                OwnReply::Lapsed(None) => TurnVerdict::Settle(TurnResult::Unknown {
                    reason: Some(BACKGROUND_REPLY_LAPSED.to_string()),
                }),
                OwnReply::Waiting => TurnVerdict::Pending(TurnResult::Running),
            };
        }
    }
    if evidence.agent_gone {
        exited()
    } else if ended {
        TurnVerdict::Pending(TurnResult::unknown())
    } else if typed.busy && !evidence.working {
        TurnVerdict::Pending(TurnResult::Unknown {
            reason: Some(BUSY_WITHOUT_COMPLETION.to_string()),
        })
    } else {
        TurnVerdict::Pending(TurnResult::Running)
    }
}

/// Why a command the agent ran itself has no result.
pub const SLASH_COMMAND: &str = "a Claude slash command starts no turn to report on";

/// A turn typed into a running one whose completion its transcript does not show yet: pending.
pub const BUSY_WITHOUT_COMPLETION: &str =
    "typed while a turn was running, and the transcript records no completion for it";

/// Why a message whose work went on in the background ended without a reply of its own.
pub const BACKGROUND_REPLY_LAPSED: &str =
    "its work went on in the background; the agent's reply comes when that work ends";

/// How long a typed message waits, after the agent last wrote for it, for its reply to the
/// notice of the work it moved to the background. Then it ends with what it has, and a later
/// reply is delivered as one the agent started itself.
pub const BACKGROUND_REPLY_BOUND_MS: u64 = 120_000;

/// One transcript record as the background-work rules read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkEntry {
    /// A message somebody typed, stamped as its user row is.
    Typed {
        started_at: Option<String>,
        text: String,
    },
    /// Work the agent moved to the background, by the runtime's own task ids.
    Started { tasks: Vec<String> },
    /// The runtime woke the agent because background work ended. `tasks` is what it names;
    /// empty when it names nothing this can match.
    Notice { tasks: Vec<String> },
    /// A final text the agent wrote: an assistant message that stopped for good.
    Text { text: String, at: Option<String> },
}

/// Whose a final text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextOwner {
    /// The message typed at this index of the entries.
    Typed(usize),
    /// A reply to a notice whose work no typed message started, or text before any message.
    Unmatched,
}

/// A final text and the message it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedText {
    pub entry: usize,
    pub text: String,
    pub at: Option<String>,
    pub owner: TextOwner,
    /// Written in reply to a notice rather than to the typed message itself.
    pub notice_reply: bool,
}

struct WorkTask {
    id: String,
    owner: TextOwner,
    notice: Option<usize>,
}

/// The one mapping of transcript records to messages. A typed message opens a wake of its own;
/// work moved to the background belongs to the wake it was started in; a notice opens a wake
/// owned by whoever started the work it names, and one naming no known work is unmatched.
fn walk(entries: &[WorkEntry]) -> (Vec<OwnedText>, Vec<WorkTask>) {
    let mut owner = TextOwner::Unmatched;
    let mut notice_reply = false;
    let mut texts = Vec::new();
    let mut tasks: Vec<WorkTask> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        match entry {
            WorkEntry::Typed { .. } => {
                owner = TextOwner::Typed(index);
                notice_reply = false;
            }
            WorkEntry::Started { tasks: started } => {
                tasks.extend(started.iter().map(|id| WorkTask {
                    id: id.clone(),
                    owner,
                    notice: None,
                }));
            }
            WorkEntry::Notice { tasks: named } => {
                owner = TextOwner::Unmatched;
                notice_reply = true;
                for id in named {
                    let Some(task) = tasks
                        .iter_mut()
                        .rev()
                        .find(|task| &task.id == id && task.notice.is_none())
                    else {
                        continue;
                    };
                    task.notice = Some(index);
                    if owner == TextOwner::Unmatched {
                        owner = task.owner;
                    }
                }
            }
            WorkEntry::Text { text, at } => texts.push(OwnedText {
                entry: index,
                text: text.clone(),
                at: at.clone(),
                owner,
                notice_reply,
            }),
        }
    }
    (texts, tasks)
}

/// Every final text the agent wrote, in order, each with the message it belongs to.
pub fn text_owners(entries: &[WorkEntry]) -> Vec<OwnedText> {
    walk(entries).0
}

enum OwnReply {
    /// No background work touches the message: the located answer stands.
    Today,
    Waiting,
    Reply(OwnText),
    /// The bound passed while its work was still out; the text it has, if any.
    Lapsed(Option<OwnText>),
}

/// The text a message settles with, within [`MAX_TURN_RESULT_TEXT_CHARS`].
struct OwnText {
    text: String,
    truncated: bool,
}

/// `answer` after the `earlier` texts of its message, in the order they were written and a blank
/// line apart, so the person reads them in that order in one reply. The limit leaves out the
/// oldest earlier texts first; it cuts the answer only when the answer alone is too long.
fn composed(earlier: &[&str], answer: &str) -> OwnText {
    let answer_chars = answer.chars().count();
    if answer_chars >= MAX_TURN_RESULT_TEXT_CHARS {
        return OwnText {
            text: truncate_chars(answer, MAX_TURN_RESULT_TEXT_CHARS),
            truncated: answer_chars > MAX_TURN_RESULT_TEXT_CHARS || !earlier.is_empty(),
        };
    }
    let mut room = MAX_TURN_RESULT_TEXT_CHARS - answer_chars;
    let mut kept = vec![answer];
    let mut truncated = false;
    for text in earlier.iter().rev() {
        let needs = text.chars().count() + 2;
        if needs > room {
            truncated = true;
            break;
        }
        room -= needs;
        kept.push(*text);
    }
    kept.reverse();
    OwnText {
        text: kept.join("\n\n"),
        truncated,
    }
}

/// The reply of the message whose user row is stamped `at_ms`. Its row stays open until the
/// agent wrote a text of its own and answered the notice of every piece of work it moved to
/// the background; a reply to another message's notice never closes it.
fn own_reply(entries: &[WorkEntry], at_ms: u64, now_ms: u64) -> OwnReply {
    let stamped = |at: &Option<String>| stamp_of(at.as_deref());
    let Some(typed) = typed_entry(entries, at_ms) else {
        return OwnReply::Today;
    };
    let me = TextOwner::Typed(typed);
    let next = entries[typed + 1..]
        .iter()
        .position(|entry| matches!(entry, WorkEntry::Typed { .. }))
        .map_or(entries.len(), |offset| typed + 1 + offset);
    let (texts, tasks) = walk(entries);
    let tasks: Vec<&WorkTask> = tasks.iter().filter(|task| task.owner == me).collect();
    let noticed = entries[typed + 1..next]
        .iter()
        .any(|entry| matches!(entry, WorkEntry::Notice { .. }));
    if tasks.is_empty() && !noticed {
        return OwnReply::Today;
    }
    let mine: Vec<&OwnedText> = texts.iter().filter(|text| text.owner == me).collect();
    let outstanding = tasks.iter().any(|task| match task.notice {
        None => true,
        Some(notice) => !mine.iter().any(|text| text.entry > notice),
    });
    // Its answer is the last text it wrote for the message, the reply to its own notice included;
    // an intentional silence after that notice never replaces an answer it already gave. The
    // texts it wrote before the answer come first in the same reply, silences left out.
    let last = mine
        .iter()
        .rposition(|text| !is_explicit_silence(&text.text))
        .or(mine.len().checked_sub(1))
        .map(|answer| {
            let earlier: Vec<&str> = mine[..answer]
                .iter()
                .map(|text| text.text.as_str())
                .filter(|text| !text.trim().is_empty() && !is_explicit_silence(text))
                .collect();
            composed(&earlier, &mine[answer].text)
        });
    if !outstanding {
        if let Some(text) = last {
            return OwnReply::Reply(text);
        }
    }
    let since = mine.last().map_or_else(
        || match &entries[typed] {
            WorkEntry::Typed { started_at, .. } => stamped(started_at),
            _ => None,
        },
        |text| stamped(&text.at),
    );
    match since {
        Some(since) if now_ms.saturating_sub(since) < BACKGROUND_REPLY_BOUND_MS => {
            OwnReply::Waiting
        }
        _ => OwnReply::Lapsed(last),
    }
}

/// The epoch milliseconds of a transcript stamp.
pub fn stamp_of(at: Option<&str>) -> Option<u64> {
    let at = OffsetDateTime::parse(at?, &Rfc3339).ok()?;
    u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()
}

/// The index of the typed entry whose user row is stamped `at_ms`, as [`locate_turn`] stamps a
/// message's own row.
pub fn typed_entry(entries: &[WorkEntry], at_ms: u64) -> Option<usize> {
    entries.iter().position(|entry| {
        matches!(entry, WorkEntry::Typed { started_at, .. }
            if stamp_of(started_at.as_deref()) == Some(at_ms))
    })
}

/// A final text the agent wrote that the result of no message carries: a turn the agent started
/// itself, woken by the notice of work it had moved to the background, or a reply that came
/// after its message's result was settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaterAnswer {
    pub text: String,
    /// The text's own transcript stamp (epoch ms).
    pub at_ms: u64,
    /// The stamp of the record before it: input that reached the pane between the two may be a
    /// person's, who then owns the turn.
    pub after_ms: Option<u64>,
    /// The message it belongs to; `None` for a reply to a notice no message's work explains,
    /// which goes to the conversation of the last message.
    pub request_id: Option<String>,
}

/// The later answers among `entries`. `typed` names the settled message each typed entry is
/// (by its index); a typed entry it does not name was typed by someone else, and its texts are
/// never delivered as anyone's answer. A message still running has none: its own result carries
/// its reply. A finished message's answers are the texts it wrote after the one it finished
/// with: the ones before it were in its result, in front of it (silences are dropped where an
/// answer is delivered); one whose wait for its background work lapsed ([`BACKGROUND_REPLY_LAPSED`]) has all of
/// its texts; a stopped one has none, and nothing comes after Stop.
pub fn later_answers(entries: &[WorkEntry], typed: &[(usize, &TurnRecord)]) -> Vec<LaterAnswer> {
    let texts = text_owners(entries);
    let stamp_before = |entry: usize| {
        entries[..entry]
            .iter()
            .rev()
            .find_map(|earlier| match earlier {
                WorkEntry::Typed { started_at, .. } => stamp_of(started_at.as_deref()),
                WorkEntry::Text { at, .. } => stamp_of(at.as_deref()),
                WorkEntry::Started { .. } | WorkEntry::Notice { .. } => None,
            })
    };
    let mut later = Vec::new();
    for text in &texts {
        let Some(at_ms) = stamp_of(text.at.as_deref()) else {
            continue;
        };
        let request_id = match text.owner {
            TextOwner::Unmatched if text.notice_reply => None,
            TextOwner::Unmatched => continue,
            TextOwner::Typed(index) => {
                let Some((_, record)) = typed.iter().find(|(entry, _)| *entry == index) else {
                    continue;
                };
                // The settled text ends with the answer the message took; the texts before that
                // answer went out in front of it in the same reply.
                let delivered = match &record.settled {
                    Some(TurnResult::Finished { text: settled, .. }) => texts
                        .iter()
                        .rev()
                        .find(|own| {
                            own.owner == text.owner
                                && (truncate_chars(&own.text, MAX_TURN_RESULT_TEXT_CHARS)
                                    == *settled
                                    || settled.ends_with(&format!("\n\n{}", own.text)))
                        })
                        .is_some_and(|answer| text.entry > answer.entry),
                    Some(TurnResult::Unknown { reason })
                        if reason.as_deref() == Some(BACKGROUND_REPLY_LAPSED) =>
                    {
                        true
                    }
                    _ => false,
                };
                if !delivered {
                    continue;
                }
                Some(record.request_id.clone())
            }
        };
        later.push(LaterAnswer {
            text: text.text.clone(),
            at_ms,
            after_ms: stamp_before(text.entry),
            request_id,
        });
    }
    later
}

/// The records of an mhc, omo, omp or pi transcript that background work shows in:
/// `work-custody` entries (`state: open` lists the work running in the background by id), the
/// runtime's `custom_message` notices (`*:notification`, `omo-senpi:wake`), typed user rows and
/// assistant messages that stopped for good. `None` for any other agent: its transcript shows
/// no such notices, so its answers are located as before.
pub fn work_entries(kind: ReferenceNativeHistoryKind, bytes: &[u8]) -> Option<Vec<WorkEntry>> {
    use serde_json::Value;
    if !matches!(
        kind,
        ReferenceNativeHistoryKind::Omo
            | ReferenceNativeHistoryKind::Omp
            | ReferenceNativeHistoryKind::Pi
    ) {
        return None;
    }
    let texts = |content: &Value| -> String {
        match content {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    };
    let mut entries = Vec::new();
    let mut running: Vec<String> = Vec::new();
    // Work the custody record shows ended, not yet named by a notice.
    let mut ended: Vec<String> = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let at = row["timestamp"].as_str().map(str::to_string);
        match row["type"].as_str() {
            Some("message") => {
                let message = &row["message"];
                let text = texts(&message["content"]);
                if text.trim().is_empty() {
                    continue;
                }
                match message["role"].as_str() {
                    Some("user") => entries.push(WorkEntry::Typed {
                        started_at: at,
                        text,
                    }),
                    Some("assistant") if message["stopReason"] == "stop" => {
                        entries.push(WorkEntry::Text { text, at });
                    }
                    _ => {}
                }
            }
            Some("custom")
                if row["customType"] == "work-custody" && row["data"]["kind"] == "background" =>
            {
                let data = &row["data"];
                let ids: Vec<String> = data["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item["id"].as_str().map(str::to_string))
                    .collect();
                if data["state"] == "open" {
                    let new: Vec<String> =
                        ids.into_iter().filter(|id| !running.contains(id)).collect();
                    if !new.is_empty() {
                        running.extend(new.iter().cloned());
                        entries.push(WorkEntry::Started { tasks: new });
                    }
                } else {
                    for id in ids {
                        if let Some(at) = running.iter().position(|open| *open == id) {
                            running.remove(at);
                            ended.push(id);
                        }
                    }
                }
            }
            Some("custom_message") => {
                let source = row["customType"].as_str().unwrap_or_default();
                if !(source.ends_with(":notification") || source == "omo-senpi:wake") {
                    continue;
                }
                // The work a notice names: its task ids, else the ids its text names, else the
                // work the custody record showed ending since the last notice.
                let mut named: Vec<String> = row["details"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|group| group["details"].as_array().into_iter().flatten())
                    .filter_map(|task| task["task_id"].as_str().map(str::to_string))
                    .collect();
                if named.is_empty() {
                    let content = texts(&row["content"]);
                    named = content
                        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                        .filter(|word| running.iter().chain(&ended).any(|id| id.as_str() == *word))
                        .map(str::to_string)
                        .collect();
                }
                if named.is_empty() {
                    named = std::mem::take(&mut ended);
                }
                ended.retain(|id| !named.contains(id));
                running.retain(|id| !named.contains(id));
                entries.push(WorkEntry::Notice { tasks: named });
            }
            _ => {}
        }
    }
    Some(entries)
}

#[derive(Debug, thiserror::Error)]
pub enum TurnStoreError {
    #[error("the request id already names another message")]
    RequestConflict,
    #[error("the request id was closed; its message is not typed")]
    Closed,
    #[error("the turn result store failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("the turn result store is corrupt: {0}")]
    Corrupt(#[from] serde_json::Error),
}

#[derive(Default, Serialize, Deserialize)]
struct Persisted {
    records: Vec<TurnRecord>,
    /// When the newest record dropped to make room was made. A store without it (new, unreadable
    /// or written by an older build) starts with the time it was opened: what came before is not
    /// known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dropped_at_ms: Option<u64>,
    /// Ids no message is accepted under any more, with the time each was closed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    closed: BTreeMap<String, u64>,
}

/// How long a closed id stays refused. A sender never types a message this old.
const CLOSED_KEPT_MS: u64 = 24 * 60 * 60 * 1000;
/// How far before the send a dropped record still counts against "never received".
const CLOSE_MARGIN_MS: u64 = 60 * 1000;

/// What [`TurnResultStore::close`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Closing {
    /// Never accepted, and refused from now on.
    Closed,
    /// A record of the message is held.
    Held(Box<TurnRecord>),
    /// No record, but one may have been dropped.
    Unknown,
}

/// The durable request records of one daemon. Blocking: every change is written before it returns,
/// and a failed write leaves the records as they were.
///
/// Two daemons hold the same file while one hands over to the next, and both write it. Every change
/// therefore takes the file's lock, reads what the file holds now and edits that, so neither erases
/// what the other recorded or settled.
pub struct TurnResultStore {
    path: PathBuf,
    records: HashMap<String, TurnRecord>,
    dropped_at_ms: u64,
    closed: BTreeMap<String, u64>,
}

impl TurnResultStore {
    /// Opens the store. A file that cannot be read or parsed is moved aside, logged, and a
    /// fresh store takes its place; only a file that cannot be moved aside is an error.
    pub fn open(path: PathBuf) -> Result<Self, TurnStoreError> {
        let read = std::fs::read(&path).and_then(|raw| {
            serde_json::from_slice::<Persisted>(&raw)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        });
        let persisted = match read {
            Ok(persisted) => persisted,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Persisted::default(),
            Err(error) => {
                let mut aside = path.as_os_str().to_os_string();
                let stamp = OffsetDateTime::now_utc().unix_timestamp_nanos();
                aside.push(format!(".corrupt-{stamp}"));
                std::fs::rename(&path, &aside)?;
                tracing::error!(%error, "the turn result store was unreadable and was moved aside");
                Persisted::default()
            }
        };
        let known_since = persisted.dropped_at_ms;
        let mut store = Self {
            path,
            records: persisted
                .records
                .into_iter()
                .map(|record| (record.request_id.clone(), record))
                .collect(),
            dropped_at_ms: known_since.unwrap_or_else(now_ms),
            closed: persisted.closed,
        };
        if known_since.is_none() {
            // Kept, so a later restart does not start over.
            if let Err(error) = store.refresh().and_then(|_lock| store.change(|_| {})) {
                tracing::warn!(%error, "the turn result store could not be written");
            }
        }
        Ok(store)
    }

    /// Closes `request_id`, sent `age_ms` before `now_ms`, unless it was or may have been
    /// accepted. A spawn's first prompt also answers to the spawn's request id.
    pub fn close(
        &mut self,
        request_id: &str,
        age_ms: u64,
        now_ms: u64,
    ) -> Result<Closing, TurnStoreError> {
        let _lock = self.refresh()?;
        if self.closed.contains_key(request_id) {
            return Ok(Closing::Closed);
        }
        if let Some(record) = self
            .get(request_id)
            .or_else(|| self.get(&format!("{request_id}:prompt")))
        {
            return Ok(Closing::Held(Box::new(record.clone())));
        }
        if self.dropped_at_ms >= now_ms.saturating_sub(age_ms.saturating_add(CLOSE_MARGIN_MS)) {
            return Ok(Closing::Unknown);
        }
        let mut closed = self.closed.clone();
        closed.retain(|_, at| now_ms.saturating_sub(*at) < CLOSED_KEPT_MS);
        closed.insert(request_id.to_string(), now_ms);
        let before = std::mem::replace(&mut self.closed, closed);
        if let Err(error) = self.change(|_| {}) {
            self.closed = before;
            return Err(error);
        }
        Ok(Closing::Closed)
    }

    fn is_closed(&self, request_id: &str) -> bool {
        let spawn = request_id.strip_suffix(":prompt").unwrap_or(request_id);
        self.closed.contains_key(request_id) || self.closed.contains_key(spawn)
    }

    pub fn get(&self, request_id: &str) -> Option<&TurnRecord> {
        self.records.get(request_id).or_else(|| {
            self.records
                .values()
                .find(|record| record.alias.as_deref() == Some(request_id))
        })
    }

    /// The settled records of messages typed into `conversation`.
    pub fn settled_in(&self, conversation: &str) -> Vec<TurnRecord> {
        self.records
            .values()
            .filter(|record| record.settled.is_some())
            .filter(|record| {
                record
                    .typed
                    .as_ref()
                    .is_some_and(|typed| typed.conversation_id.as_deref() == Some(conversation))
            })
            .cloned()
            .collect()
    }

    /// Settled records subscribers were not told of yet.
    pub fn unpublished(&self) -> Vec<TurnRecord> {
        self.records
            .values()
            .filter(|record| record.settled.is_some() && !record.published)
            .cloned()
            .collect()
    }

    pub fn mark_published(&mut self, request_id: &str) -> Result<(), TurnStoreError> {
        let _lock = self.refresh()?;
        if !self.records.contains_key(request_id) {
            return Ok(());
        }
        self.change(|records| {
            if let Some(record) = records.get_mut(request_id) {
                record.published = true;
            }
        })
    }

    /// The unsettled records of `session_id`, or of every session.
    pub fn unsettled(&self, session_id: Option<&str>) -> Vec<TurnRecord> {
        self.records
            .values()
            .filter(|record| record.settled.is_none())
            .filter(|record| session_id.is_none_or(|id| record.session_id == id))
            .cloned()
            .collect()
    }

    /// Records a request before its message is typed, or queued to be typed. One request id is
    /// one message: the same id with different text is always a conflict, and so is the same text
    /// for another pane once it was (or may have been) typed. The same message again is left
    /// alone; a message that was never typed may move to the pane that replaced its own. Returns
    /// what was held before, for [`Self::restore`].
    pub fn record(&mut self, mut record: TurnRecord) -> Result<Option<TurnRecord>, TurnStoreError> {
        let _lock = self.refresh()?;
        if self.is_closed(&record.request_id)
            || record.alias.as_deref().is_some_and(|id| self.is_closed(id))
        {
            return Err(TurnStoreError::Closed);
        }
        let previous = self.records.get(&record.request_id).cloned();
        if let Some(existing) = &previous {
            let other_pane = !existing.session_id.is_empty()
                && !record.session_id.is_empty()
                && existing.session_id != record.session_id;
            if existing.text != record.text || (other_pane && existing.typed.is_some()) {
                return Err(TurnStoreError::RequestConflict);
            }
            let unnamed = record.session_id.is_empty() && !existing.session_id.is_empty();
            // Queued again (a drain that runs once more, inbox mail asked for again), or typed
            // again: what is held already stands for it.
            let again = existing.session_id == record.session_id
                && (existing.typed.is_some()
                    || existing.settled.is_some()
                    || record.typed.is_none());
            if unnamed || again {
                return Ok(previous);
            }
            record.alias = record.alias.or_else(|| existing.alias.clone());
        }
        let mut records = self.records.clone();
        records.insert(record.request_id.clone(), record);
        let dropped_at_ms = evict(&mut records).max(self.dropped_at_ms);
        write_records(&self.path, &records, dropped_at_ms, &self.closed)?;
        self.records = records;
        self.dropped_at_ms = dropped_at_ms;
        Ok(previous)
    }

    /// Names the pane of a record written before its pane existed. A message that was never typed
    /// starts over on the pane named now; one that was (or may have been) typed keeps its pane.
    pub fn attach(&mut self, request_id: &str, session_id: &str) -> Result<(), TurnStoreError> {
        let _lock = self.refresh()?;
        let Some(held) = self.records.get(request_id) else {
            return Ok(());
        };
        if held.session_id == session_id || held.typed.is_some() {
            return Ok(());
        }
        let mut record = held.clone();
        record.session_id = session_id.to_string();
        record.typed = None;
        record.settled = None;
        record.published = false;
        self.change(|records| {
            records.insert(record.request_id.clone(), record);
        })
    }

    /// Undoes [`Self::record`] for a message that was not typed after all.
    pub fn restore(
        &mut self,
        request_id: &str,
        previous: Option<TurnRecord>,
    ) -> Result<(), TurnStoreError> {
        let _lock = self.refresh()?;
        self.change(|records| match previous {
            Some(record) => {
                records.insert(request_id.to_string(), record);
            }
            None => {
                records.remove(request_id);
            }
        })
    }

    /// Changes what is known of an unsettled record's typing. Only the fields `apply` touches
    /// change, so concurrent writers do not undo each other.
    pub fn amend(
        &mut self,
        request_id: &str,
        apply: impl FnOnce(&mut TypedTurn),
    ) -> Result<(), TurnStoreError> {
        let _lock = self.refresh()?;
        let Some(held) = self
            .records
            .get(request_id)
            .filter(|record| record.settled.is_none())
        else {
            return Ok(());
        };
        let mut record = held.clone();
        if let Some(typed) = record.typed.as_mut() {
            apply(typed);
        }
        if record == *held {
            return Ok(());
        }
        self.change(|records| {
            records.insert(record.request_id.clone(), record);
        })
    }

    /// Settles a record once. Returns it only when this call settled it.
    pub fn settle(
        &mut self,
        request_id: &str,
        result: TurnResult,
    ) -> Result<Option<TurnRecord>, TurnStoreError> {
        let _lock = self.refresh()?;
        let Some(mut record) = self
            .records
            .get(request_id)
            .filter(|record| record.settled.is_none())
            .cloned()
        else {
            return Ok(None);
        };
        record.settled = Some(result);
        self.change(|records| {
            records.insert(record.request_id.clone(), record.clone());
        })?;
        Ok(Some(record))
    }

    /// Takes the file's lock, held until the returned file is dropped, and reads what the file
    /// holds now. A file written without the drop time is from a daemon that keeps none: what it
    /// left out is not known, so nothing held here is forgotten and the drop time moves to now.
    fn refresh(&mut self) -> Result<std::fs::File, TurnStoreError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut name = self.path.as_os_str().to_os_string();
        name.push(".lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(name)?;
        lock.lock()?;
        let raw = match std::fs::read(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(lock),
            Err(error) => return Err(error.into()),
        };
        let persisted: Persisted = serde_json::from_slice(&raw)?;
        let read = persisted
            .records
            .into_iter()
            .map(|record| (record.request_id.clone(), record));
        match persisted.dropped_at_ms {
            Some(dropped_at_ms) => {
                self.records = read.collect();
                self.dropped_at_ms = self.dropped_at_ms.max(dropped_at_ms);
                self.closed = persisted.closed;
            }
            None => {
                self.records.extend(read);
                self.dropped_at_ms = now_ms();
            }
        }
        Ok(lock)
    }

    fn change(
        &mut self,
        apply: impl FnOnce(&mut HashMap<String, TurnRecord>),
    ) -> Result<(), TurnStoreError> {
        let mut records = self.records.clone();
        apply(&mut records);
        write_records(&self.path, &records, self.dropped_at_ms, &self.closed)?;
        self.records = records;
        Ok(())
    }
}

fn now_ms() -> u64 {
    u64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

/// Drops the oldest records over the limit and says when the newest dropped one was made.
fn evict(records: &mut HashMap<String, TurnRecord>) -> u64 {
    let mut dropped = 0;
    while records.len() > MAX_RECORDS {
        let oldest = records
            .values()
            .min_by_key(|record| (record.settled.is_none(), record.created_at_ms))
            .map(|record| record.request_id.clone());
        match oldest {
            Some(id) => {
                if let Some(record) = records.remove(&id) {
                    dropped = dropped.max(record.created_at_ms);
                }
            }
            None => break,
        };
    }
    dropped
}

/// The records hold message and reply text, so the file is private to the owner.
fn write_records(
    path: &Path,
    records: &HashMap<String, TurnRecord>,
    dropped_at_ms: u64,
    closed: &BTreeMap<String, u64>,
) -> Result<(), TurnStoreError> {
    let payload = serde_json::to_vec(&Persisted {
        records: records.values().cloned().collect(),
        dropped_at_ms: Some(dropped_at_ms),
        closed: closed.clone(),
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temp = path.as_os_str().to_os_string();
    temp.push(".tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(&payload)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(request_id: &str) -> TurnRecord {
        serde_json::from_value(serde_json::json!({
            "requestId": request_id, "sessionId": "s", "agent": "a", "text": "go",
            "recordedBy": "d", "createdAtMs": now_ms()
        }))
        .unwrap()
    }

    #[test]
    fn two_daemons_writing_one_store_erase_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.json");
        let mut draining = TurnResultStore::open(path.clone()).unwrap();
        draining.record(turn("old")).unwrap();
        let mut next = TurnResultStore::open(path.clone()).unwrap();
        next.record(turn("new")).unwrap();
        assert_eq!(
            next.close("never", 0, now_ms() + 120_000).unwrap(),
            Closing::Closed
        );

        draining.mark_published("old").unwrap();
        // Its last write as it stops: a turn it still owned ends.
        draining.settle("old", TurnResult::Running).unwrap();
        drop(draining);

        let mut reopened = TurnResultStore::open(path).unwrap();
        assert!(reopened.get("new").is_some(), "the new daemon's record");
        let old = reopened.get("old").unwrap();
        assert!(old.published && old.settled.is_some(), "the draining one's");
        assert!(matches!(
            reopened.record(turn("never")),
            Err(TurnStoreError::Closed)
        ));
    }
    use ferryx_remote_chat::history_parse::dispatch_reference_history;
    use ferryx_remote_chat::types::ReferenceNativeHistoryKind as Kind;
    use serde_json::{json, Value};

    const KINDS: [Kind; 3] = [Kind::Claude, Kind::Codex, Kind::Omo];
    /// 2026-12-29T10:00:00Z; row `n` of a fixture is stamped `n` seconds later.

    #[derive(Clone, Copy)]
    enum Row<'a> {
        User(&'a str),
        Answer(&'a str),
        /// An answer whose model call recorded (input, output) tokens.
        AnswerSpent(&'a str, u64, u64),
        Tool,
        /// A tool call whose model call recorded (input, output) tokens.
        ToolSpent(u64, u64),
        Compact,
        Notice,
        Interrupt,
    }

    /// The JSONL records of row `index` of a fixture.
    fn transcript_lines(kind: Kind, index: usize, row: Row<'_>) -> Vec<Value> {
        let mut lines = Vec::new();
        let at = format!("2026-12-29T10:00:{index:02}.000Z");
        let message = |role: &str, content: Value| {
            json!({"type": "message", "id": index.to_string(), "timestamp": at,
                "message": {"role": role, "content": content}})
        };
        let claude = |role: &str, content: Value| {
            json!({"type": role, "uuid": index.to_string(), "timestamp": at,
                "message": {"role": role, "content": content}})
        };
        let event =
            |payload: Value| json!({"type": "event_msg", "timestamp": at, "payload": payload});
        if let Row::AnswerSpent(_, input, output) | Row::ToolSpent(input, output) = row {
            let plain = match row {
                Row::AnswerSpent(text, ..) => Row::Answer(text),
                _ => Row::Tool,
            };
            let mut written = transcript_lines(kind, index, plain);
            let usage = json!({"input_tokens": input, "output_tokens": output});
            if kind == Kind::Codex {
                written.push(event(json!({"type": "token_count",
                    "info": {"last_token_usage": usage}})));
            } else if let Some(last) = written.last_mut() {
                last["message"]["usage"] = usage;
            }
            return written;
        }
        match (kind, row) {
            (Kind::Claude, Row::User(text)) => lines.push(claude("user", json!(text))),
            (Kind::Claude, Row::Answer(text)) => {
                lines.push(claude("assistant", json!([{"type": "text", "text": text}])))
            }
            (Kind::Claude, Row::Tool) => lines.push(claude(
                "assistant",
                json!([{"type": "tool_use", "id": "t", "name": "Bash", "input": {}}]),
            )),
            (Kind::Claude, Row::Compact) => lines.push(json!({"type": "user",
                "timestamp": at, "isCompactSummary": true,
                "message": {"role": "user", "content": "summary"}})),
            (Kind::Claude, Row::Interrupt) => lines.push(claude(
                "user",
                json!([{"type": "text", "text": "[Request interrupted by user]"}]),
            )),
            (Kind::Codex, Row::User(text)) => {
                lines.push(event(json!({"type": "task_started", "turn_id": at})));
                lines.push(event(json!({"type": "user_message", "message": text})));
            }
            (Kind::Codex, Row::Answer(text)) => lines.push(event(
                json!({"type": "agent_message", "message": text, "phase": "final_answer"}),
            )),
            (Kind::Codex, Row::Tool) => lines.push(json!({"type": "response_item",
                "timestamp": at, "payload": {"type": "function_call",
                "name": "exec_command", "arguments": "{}", "call_id": "c"}})),
            (Kind::Codex, Row::Compact) => {
                lines.push(json!({"type": "compacted", "timestamp": at,
                    "payload": {"message": "summary"}}));
                lines.push(event(json!({"type": "context_compacted"})));
            }
            (Kind::Codex, Row::Interrupt) => lines.push(event(
                json!({"type": "turn_aborted", "reason": "interrupted"}),
            )),
            (_, Row::User(text)) => {
                lines.push(message("user", json!([{"type": "text", "text": text}])))
            }
            (_, Row::Answer(text)) => lines.push(message(
                "assistant",
                json!([{"type": "text", "text": text}]),
            )),
            (_, Row::Tool) => lines.push(message(
                "assistant",
                json!([{"type": "toolCall", "id": "t", "name": "bash", "arguments": {}}]),
            )),
            (_, Row::Compact) => lines.push(json!({"type": "compaction",
                "id": index.to_string(), "timestamp": at, "summary": "summary"})),
            (_, Row::Notice) => lines.push(json!({"type": "custom_message",
                "customType": "system-notice", "timestamp": at, "display": true,
                "content": "<system-notice>a task finished</system-notice>"})),
            (_, Row::Interrupt) => {}
            // Written above, with their usage.
            (_, Row::AnswerSpent(..) | Row::ToolSpent(..)) => {}
        }
        lines
    }

    fn transcript(kind: Kind, rows: &[Row<'_>]) -> Vec<ReferenceTurn> {
        let lines: Vec<Value> = rows
            .iter()
            .enumerate()
            .flat_map(|(index, row)| transcript_lines(kind, index, *row))
            .collect();
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        dispatch_reference_history(kind, text.join("\n").as_bytes()).expect("fixture parses")
    }

    /// A message typed into a conversation nobody had typed in yet.
    fn typed() -> TypedTurn {
        TypedTurn {
            instance: "run-1".into(),
            cursor: 10,
            anchor: TurnAnchor::Empty,
            confirmed: true,
            busy: false,
            conversation_id: Some("conv-1".into()),
            transcript_path: None,
            started: false,
            ended: false,
            stopped: false,
        }
    }

    fn evidence(turns: &[ReferenceTurn]) -> TurnEvidence<'_> {
        TurnEvidence {
            page: Some((turns, false)),
            conversation_id: Some("conv-1"),
            end: Some(TurnEnd::Completed),
            ..TurnEvidence::default()
        }
    }

    fn finished(text: &str) -> TurnVerdict {
        TurnVerdict::Settle(TurnResult::Finished {
            text: text.into(),
            truncated: false,
            usage: None,
        })
    }

    fn unknown() -> TurnVerdict {
        TurnVerdict::Settle(TurnResult::unknown())
    }

    #[test]
    fn maho_panes_use_the_omo_reader() {
        assert_eq!(Kind::from_registry_id("maho"), Kind::Omo);
    }

    #[test]
    fn each_provider_returns_only_the_answer_to_this_message() {
        for kind in KINDS {
            let before = transcript(kind, &[Row::User("ping"), Row::Answer("pong-1")]);
            // Typed after the first "ping": the anchor is read from the transcript then.
            let mut again = typed();
            again.anchor = TurnAnchor::of(&before, false);
            assert!(matches!(again.anchor, TurnAnchor::After { .. }), "{kind:?}");
            assert_eq!(
                judge_turn("ping", &again, &evidence(&before)),
                TurnVerdict::Pending(TurnResult::Running),
                "{kind:?}: the earlier identical message is not this one"
            );
            let after = transcript(
                kind,
                &[
                    Row::User("ping"),
                    Row::Answer("pong-1"),
                    Row::User("ping"),
                    Row::Answer("pong-2"),
                ],
            );
            assert_eq!(
                judge_turn("ping", &again, &evidence(&after)),
                finished("pong-2"),
                "{kind:?}"
            );
            // An anchor that could not be read attributes nothing.
            let mut unread = again.clone();
            unread.anchor = TurnAnchor::Unread;
            assert_eq!(
                judge_turn("ping", &unread, &evidence(&after)),
                TurnVerdict::Pending(TurnResult::unknown()),
                "{kind:?}"
            );
            // Once the turn has ended nothing can attribute it any more.
            unread.ended = true;
            assert_eq!(
                judge_turn("ping", &unread, &evidence(&after)),
                unknown(),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn finished_needs_the_transcripts_end_of_turn() {
        for kind in KINDS {
            let turns = transcript(kind, &[Row::User("go"), Row::Answer("partial")]);
            let mut idle = typed();
            (idle.started, idle.ended) = (true, true);
            let open = TurnEvidence {
                end: Some(TurnEnd::Open),
                ..evidence(&turns)
            };
            assert_eq!(
                judge_turn("go", &idle, &open),
                TurnVerdict::Pending(TurnResult::unknown()),
                "{kind:?}: an idle reading is not an end of turn"
            );
            let interrupted = TurnEvidence {
                end: Some(TurnEnd::Interrupted),
                ..evidence(&turns)
            };
            assert_eq!(
                judge_turn("go", &idle, &interrupted),
                TurnVerdict::Settle(TurnResult::Stopped),
                "{kind:?}"
            );
            let tool = transcript(kind, &[Row::User("go"), Row::Answer("let me"), Row::Tool]);
            assert_eq!(
                judge_turn("go", &typed(), &evidence(&tool)),
                TurnVerdict::Pending(TurnResult::Running),
                "{kind:?}: interim prose before a tool call is not the answer"
            );
        }
    }

    #[test]
    fn a_finished_turn_carries_the_tokens_of_exactly_its_model_calls() {
        for kind in KINDS {
            // The earlier turn's calls are not this message's.
            let rows = [
                Row::User("earlier"),
                Row::AnswerSpent("old", 1_000, 1_000),
                Row::User("go"),
                Row::ToolSpent(10, 5),
                Row::AnswerSpent("done", 100, 20),
            ];
            let turns = transcript(kind, &rows);
            let mut after = typed();
            after.anchor = TurnAnchor::of(&transcript(kind, &rows[..2]), false);
            assert_eq!(
                judge_turn("go", &after, &evidence(&turns)),
                TurnVerdict::Settle(TurnResult::Finished {
                    text: "done".into(),
                    truncated: false,
                    usage: Some(135),
                }),
                "{kind:?}"
            );
            // A turn whose calls record no usage has none: unknown, not zero.
            let bare = transcript(kind, &[Row::User("go"), Row::Tool, Row::Answer("done")]);
            assert_eq!(
                judge_turn("go", &typed(), &evidence(&bare)),
                finished("done"),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_slash_command_settles_only_when_its_turn_wrote_no_message() {
        let empty = transcript(Kind::Claude, &[]);
        let mut running = typed();
        running.started = true;
        let command = TurnEvidence {
            slash_command: true,
            working: true,
            ..evidence(&empty)
        };
        assert_eq!(
            judge_turn("/compact", &running, &command),
            TurnVerdict::Pending(TurnResult::Running)
        );
        let over = TurnEvidence {
            working: false,
            ..command.clone()
        };
        assert_eq!(
            judge_turn("/compact", &running, &over),
            TurnVerdict::Settle(TurnResult::Unknown {
                reason: Some(SLASH_COMMAND.into())
            })
        );
        // A text that only looks like a command and becomes a turn is judged like any other.
        let prompt = transcript(
            Kind::Claude,
            &[Row::User("/hello there"), Row::Answer("hi")],
        );
        let looks = TurnEvidence {
            slash_command: true,
            ..evidence(&prompt)
        };
        assert_eq!(judge_turn("/hello there", &typed(), &looks), finished("hi"));
    }

    #[test]
    fn other_input_is_judged_from_the_transcript_alone() {
        // Somebody's keys typed into the same input box change the message's own text.
        let merged = transcript(Kind::Claude, &[Row::User("xgo"), Row::Answer("done")]);
        let mut ended = typed();
        ended.ended = true;
        assert_eq!(judge_turn("go", &ended, &evidence(&merged)), unknown());
        // A staged file mention may be rewritten into its path.
        let rewritten = transcript(
            Kind::Claude,
            &[
                Row::User("look at /tmp/x/shot.png please"),
                Row::Answer("seen"),
            ],
        );
        assert_eq!(
            judge_turn("look at @shot.png please", &typed(), &evidence(&rewritten)),
            finished("seen")
        );
        // Another person's message after the row has a row of its own.
        let both = transcript(
            Kind::Claude,
            &[
                Row::User("go"),
                Row::User("theirs"),
                Row::Answer("for theirs"),
            ],
        );
        let mut ended = typed();
        ended.ended = true;
        assert_eq!(judge_turn("go", &ended, &evidence(&both)), unknown());
    }

    #[test]
    fn a_message_typed_into_a_running_turn_settles_only_from_the_transcript() {
        let turns = transcript(Kind::Claude, &[Row::User("go"), Row::Answer("done")]);
        let mut busy = typed();
        (busy.busy, busy.ended) = (true, true);
        assert_eq!(judge_turn("go", &busy, &evidence(&turns)), finished("done"));
        let gone = TurnEvidence {
            agent_gone: true,
            ..evidence(&turns)
        };
        assert_eq!(judge_turn("go", &busy, &gone), finished("done"));
        let open = TurnEvidence {
            end: Some(TurnEnd::Open),
            ..evidence(&turns)
        };
        assert!(matches!(
            judge_turn("go", &busy, &open),
            TurnVerdict::Pending(TurnResult::Unknown { reason: Some(_) })
        ));
    }

    /// A stopped turn whose agent goes on (its command runs on in the background) is still
    /// running; once the pane stops working it is stopped, even when an answer came meanwhile.
    #[test]
    fn a_stopped_turn_ends_only_when_the_pane_stops_and_never_with_its_answer() {
        for kind in KINDS {
            let turns = transcript(kind, &[Row::User("go"), Row::Answer("NEVER")]);
            let stopped = TypedTurn {
                stopped: true,
                ..typed()
            };
            let working = TurnEvidence {
                working: true,
                end: Some(TurnEnd::Completed),
                ..evidence(&turns)
            };
            assert_eq!(
                judge_turn("go", &stopped, &working),
                TurnVerdict::Pending(TurnResult::Running),
                "{kind:?}"
            );
            let idle = TurnEvidence {
                working: false,
                ..working
            };
            assert_eq!(
                judge_turn("go", &stopped, &idle),
                TurnVerdict::Settle(TurnResult::Stopped),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_claude_interrupt_row_is_not_another_users_turn() {
        let turns = transcript(Kind::Claude, &[Row::User("go"), Row::Interrupt]);
        let interrupted = TurnEvidence {
            end: Some(TurnEnd::Interrupted),
            ..evidence(&turns)
        };
        assert_eq!(
            judge_turn("go", &typed(), &interrupted),
            TurnVerdict::Settle(TurnResult::Stopped)
        );
    }

    #[test]
    fn another_user_turn_compaction_and_rotation_answer_unknown() {
        for kind in KINDS {
            let during = transcript(
                kind,
                &[
                    Row::User("first"),
                    Row::Answer("partial"),
                    Row::User("second"),
                    Row::Answer("for both"),
                ],
            );
            let mut ended = typed();
            ended.ended = true;
            assert_eq!(
                judge_turn("first", &ended, &evidence(&during)),
                unknown(),
                "{kind:?}"
            );
        }
        for kind in [Kind::Claude, Kind::Omo] {
            let compacted = transcript(
                kind,
                &[Row::User("first"), Row::Compact, Row::Answer("after")],
            );
            let mut ended = typed();
            ended.ended = true;
            assert_eq!(
                judge_turn("first", &ended, &evidence(&compacted)),
                unknown(),
                "{kind:?}"
            );
        }
        let turns = transcript(Kind::Claude, &[Row::User("hi"), Row::Answer("yes")]);
        let mut rotated = typed();
        rotated.conversation_id = Some("conv-0".into());
        assert_eq!(judge_turn("hi", &rotated, &evidence(&turns)), unknown());
    }

    /// Codex records a compaction beside its turns and drops none, so the answer is still this
    /// message's.
    #[test]
    fn a_codex_compaction_keeps_the_messages_own_answer() {
        let turns = transcript(
            Kind::Codex,
            &[Row::User("first"), Row::Compact, Row::Answer("after")],
        );
        assert_eq!(
            judge_turn("first", &typed(), &evidence(&turns)),
            finished("after")
        );
    }

    #[test]
    fn a_runtime_notice_is_not_a_user_turn_and_its_reply_is_not_the_answer() {
        let turns = transcript(
            Kind::Omo,
            &[
                Row::User("go"),
                Row::Answer("done"),
                Row::Notice,
                Row::Answer("about the task"),
            ],
        );
        assert_eq!(
            judge_turn("go", &typed(), &evidence(&turns)),
            finished("done")
        );
    }

    #[test]
    fn a_long_reply_is_cut_and_says_so() {
        let long = "a".repeat(MAX_TURN_RESULT_TEXT_CHARS + 1);
        let turns = transcript(Kind::Claude, &[Row::User("go"), Row::Answer(&long)]);
        assert!(matches!(
            judge_turn("go", &typed(), &evidence(&turns)),
            TurnVerdict::Settle(TurnResult::Finished { text, truncated: true, .. })
                if text.len() == MAX_TURN_RESULT_TEXT_CHARS
        ));
    }

    #[test]
    fn a_gone_pane_is_judged_from_its_transcript_first() {
        for kind in KINDS {
            let turns = transcript(kind, &[Row::User("go"), Row::Answer("done")]);
            let gone = TurnEvidence {
                agent_gone: true,
                ..evidence(&turns)
            };
            assert_eq!(judge_turn("go", &typed(), &gone), finished("done"));
            let cut = TurnEvidence {
                end: Some(TurnEnd::Open),
                ..gone
            };
            assert!(matches!(
                judge_turn("go", &typed(), &cut),
                TurnVerdict::Settle(TurnResult::Failed { code, .. })
                    if code == TURN_RESULT_AGENT_EXITED_CODE
            ));
        }
    }

    #[test]
    fn only_provider_readings_after_the_message_mark_the_turn() {
        use AgentControlState::{Idle, Working};
        use AgentStateSource::{Provider, Screen};
        let reading = |sequence, state, state_source| AgentObservation {
            sequence,
            session_id: "s".into(),
            state,
            state_source,
            tier: crate::AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            state_since_ms: None,
            screen_changed_at_ms: None,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
            read: false,
        };
        let mut turn = typed();
        let ignored = [
            reading(9, Working, Provider),
            reading(11, Idle, Provider),
            reading(12, Working, Screen),
            reading(13, Idle, Screen),
        ];
        assert!(!turn.note_readings("s", "run-1", &ignored));
        let edges = [reading(14, Working, Provider), reading(15, Idle, Provider)];
        assert!(turn.note_readings("s", "run-1", &edges));
        assert!(turn.started && turn.ended);
    }

    fn record(id: &str, session: &str, text: &str) -> TurnRecord {
        TurnRecord {
            request_id: id.into(),
            session_id: session.into(),
            agent: "claude".into(),
            text: text.into(),
            recorded_by: "run-1".into(),
            typed: None,
            settled: None,
            alias: None,
            published: false,
            created_at_ms: 1,
        }
    }

    #[test]
    fn records_survive_a_restart_settle_once_and_keep_their_publication() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("turns.json");
        let mut store = TurnResultStore::open(path.clone()).expect("open");
        assert!(store
            .record(record("r", "s", "hi"))
            .expect("record")
            .is_none());
        assert!(store
            .settle("r", TurnResult::Stopped)
            .expect("settle")
            .is_some());
        assert!(store
            .settle("r", TurnResult::unknown())
            .expect("settle")
            .is_none());
        drop(store);
        let mut reloaded = TurnResultStore::open(path.clone()).expect("reopen");
        assert_eq!(reloaded.unpublished().len(), 1);
        reloaded.mark_published("r").expect("mark");
        assert!(reloaded.unpublished().is_empty());
    }

    fn typed_record(mut held: TurnRecord) -> TurnRecord {
        held.typed = Some(TypedTurn {
            instance: "run-1".into(),
            cursor: 0,
            anchor: TurnAnchor::Empty,
            confirmed: true,
            busy: false,
            conversation_id: None,
            transcript_path: None,
            started: false,
            ended: false,
            stopped: false,
        });
        held
    }

    #[test]
    fn one_request_id_is_one_message_on_every_pane() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut store = TurnResultStore::open(dir.path().join("turns.json")).expect("open");
        store.record(record("r", "s", "hi")).expect("record");
        store.settle("r", TurnResult::Stopped).expect("settle");
        // Different text is a conflict on the same pane and on any other.
        for pane in ["s", "t", ""] {
            assert!(matches!(
                store.record(record("r", pane, "other")),
                Err(TurnStoreError::RequestConflict)
            ));
        }
        store.record(record("r", "s", "hi")).expect("same delivery");
        assert!(store.get("r").expect("held").settled.is_some());
        store.record(record("r", "", "hi")).expect("spawn retry");
        assert_eq!(store.get("r").expect("held").session_id, "s");
        // Never typed: the same message may go to the pane that replaced its own.
        store
            .record(record("r", "t", "hi"))
            .expect("replacement pane");
        let held = store.get("r").expect("held");
        assert_eq!((held.session_id.as_str(), &held.settled), ("t", &None));
    }

    #[test]
    fn a_typed_message_never_moves_to_another_pane() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut store = TurnResultStore::open(dir.path().join("turns.json")).expect("open");
        store
            .record(typed_record(record("r", "s", "hi")))
            .expect("typed");
        assert!(matches!(
            store.record(typed_record(record("r", "t", "hi"))),
            Err(TurnStoreError::RequestConflict)
        ));
        assert!(matches!(
            store.record(record("r", "t", "hi")),
            Err(TurnStoreError::RequestConflict)
        ));
        store.attach("r", "t").expect("attach");
        assert_eq!(store.get("r").expect("held").session_id, "s");
        // The same message queued again on its own pane keeps what is held.
        store.record(record("r", "s", "hi")).expect("again");
        assert!(store.get("r").expect("held").typed.is_some());
    }

    #[test]
    fn mail_asked_for_again_keeps_its_first_alias() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut store = TurnResultStore::open(dir.path().join("turns.json")).expect("open");
        let mut first = record("r", "s", "answer");
        first.alias = Some("mail-1".into());
        store.record(first).expect("queued");
        let mut again = record("r", "s", "answer");
        again.alias = Some("mail-2".into());
        store.record(again).expect("dispatched again");
        assert_eq!(
            store.get("r").expect("held").alias.as_deref(),
            Some("mail-1")
        );
    }

    #[test]
    fn a_corrupt_file_is_moved_aside() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("turns.json");
        std::fs::write(&path, b"{not json").expect("corrupt");
        let store = TurnResultStore::open(path.clone()).expect("fresh store");
        assert!(store.unsettled(None).is_empty());
        let aside = std::fs::read_dir(dir.path())
            .expect("dir")
            .filter_map(|entry| entry.ok())
            .find(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
            .expect("the original is kept");
        assert_eq!(std::fs::read(aside.path()).expect("read"), b"{not json");
    }

    #[test]
    fn a_failed_write_is_reported_and_changes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, b"").expect("file");
        let mut store = TurnResultStore {
            path: blocker.join("turns.json"),
            records: HashMap::new(),
            dropped_at_ms: 0,
            closed: BTreeMap::new(),
        };
        assert!(matches!(
            store.record(record("r", "s", "hi")),
            Err(TurnStoreError::Io(_))
        ));
        assert!(store.get("r").is_none());
    }

    #[test]
    fn eviction_drops_settled_records_before_unsettled_ones() {
        let mut records: HashMap<String, TurnRecord> = (0..MAX_RECORDS)
            .map(|index| {
                let mut held = record(&index.to_string(), "s", "hi");
                held.created_at_ms = 10;
                (held.request_id.clone(), held)
            })
            .collect();
        let mut settled = record("newest-settled", "s", "hi");
        settled.created_at_ms = 100;
        settled.settled = Some(TurnResult::Stopped);
        records.insert(settled.request_id.clone(), settled);
        evict(&mut records);
        assert_eq!(records.len(), MAX_RECORDS);
        assert!(!records.contains_key("newest-settled"));
    }
    /// mhc records of the sps-fix3-queue round on nirvana-build: `at` is the second of
    /// 2026-12-29T22:15:00Z each record is stamped with.
    #[derive(Clone, Copy)]
    enum Mhc<'a> {
        User(&'a str),
        Text(&'a str),
        Tool,
        Custody(&'a str, &'a str),
        Notice(&'a str),
    }

    fn mhc(rows: &[(u32, Mhc<'_>)]) -> String {
        rows.iter()
            .map(|(second, row)| {
                let at = format!(
                    "2026-12-29T22:{:02}:{:02}.000Z",
                    15 + second / 60,
                    second % 60
                );
                let message = |role: &str, content: Value, stop: &str| {
                    json!({"type": "message", "timestamp": at, "message":
                        {"role": role, "content": content, "stopReason": stop}})
                };
                match row {
                    Mhc::User(text) => message("user", json!([{"type": "text", "text": text}]), ""),
                    Mhc::Text(text) => {
                        message("assistant", json!([{"type": "text", "text": text}]), "stop")
                    }
                    Mhc::Tool => message(
                        "assistant",
                        json!([{"type": "toolCall", "id": "t", "name": "eval", "arguments": {}}]),
                        "toolUse",
                    ),
                    Mhc::Custody(state, id) => json!({"type": "custom", "timestamp": at,
                        "customType": "work-custody", "data": {"kind": "background",
                        "state": state, "items": [{"id": id}]}}),
                    Mhc::Notice(id) => json!({"type": "custom_message", "timestamp": at,
                        "customType": "senpi-terminal:notification", "display": false,
                        "content": [{"type": "text", "text": format!(
                            "<system-reminder>Background terminal session {id} finished: completed (exit code 0).</system-reminder>")}]}),
                }
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The verdict on `sent`, typed after `before` rows, once the transcript holds `rows`,
    /// `now` seconds after 22:15:00.
    fn mhc_verdict(sent: &str, before: usize, rows: &[(u32, Mhc<'_>)], now: u64) -> TurnVerdict {
        let page = |rows: &[(u32, Mhc<'_>)]| {
            dispatch_reference_history(Kind::Omo, mhc(rows).as_bytes()).expect("fixture parses")
        };
        let mut message = typed();
        message.anchor = TurnAnchor::of(&page(&rows[..before]), false);
        let bytes = mhc(rows);
        let turns = page(rows);
        let work = work_entries(Kind::Omo, bytes.as_bytes()).expect("mhc records work");
        let evidence = TurnEvidence {
            work: Some(&work),
            now_ms: 1_798_582_500_000 + now * 1000,
            ..evidence(&turns)
        };
        judge_turn(sent, &message, &evidence)
    }

    #[test]
    fn a_reply_to_another_message_s_background_notice_does_not_finish_this_one() {
        use Mhc::*;
        // r1-app moved its sleep to the background and ended with NO_REPLY; r2-long was typed,
        // moved its own sleep to the background, and bash_1's notice woke the agent inside
        // r2-long's turn: R1-DONE answers r1-app, not r2-long.
        let mut rows = vec![
            (20, User("r1-app")),
            (23, Tool),
            (29, Custody("open", "bash_1")),
            (31, Text("NO_REPLY")),
            (57, User("r2-long")),
            (61, Tool),
            (64, Custody("passive", "bash_1")),
            (66, Custody("open", "bash_2")),
            (66, Notice("bash_1")),
            (68, Text("R1-DONE")),
        ];
        assert_eq!(
            mhc_verdict("r2-long", 4, &rows, 70),
            TurnVerdict::Pending(TurnResult::Running),
            "R1-DONE replies to bash_1, which r1-app started"
        );
        rows.extend([
            (86, Custody("passive", "bash_2")),
            (86, Notice("bash_2")),
            (88, Text("R2-DONE")),
        ]);
        assert_eq!(mhc_verdict("r2-long", 4, &rows, 90), finished("R2-DONE"));

        let work = work_entries(Kind::Omo, mhc(&rows).as_bytes()).unwrap();
        let owned = text_owners(&work);
        let owners: Vec<(&str, TextOwner, bool)> = owned
            .iter()
            .map(|text| (text.text.as_str(), text.owner, text.notice_reply))
            .collect();
        assert_eq!(
            owners,
            [
                ("NO_REPLY", TextOwner::Typed(0), false),
                ("R1-DONE", TextOwner::Typed(0), true),
                ("R2-DONE", TextOwner::Typed(3), true),
            ]
        );
    }

    #[test]
    fn a_message_whose_work_went_to_the_background_waits_for_its_notice_within_the_bound() {
        use Mhc::*;
        let started = [
            (0, User("r1-app")),
            (3, Tool),
            (9, Custody("open", "bash_1")),
            (11, Text("NO_REPLY")),
        ];
        assert_eq!(
            mhc_verdict("r1-app", 0, &started, 12),
            TurnVerdict::Pending(TurnResult::Running)
        );
        let bound = BACKGROUND_REPLY_BOUND_MS / 1000;
        assert_eq!(
            mhc_verdict("r1-app", 0, &started, 11 + bound),
            finished("NO_REPLY"),
            "past the bound it ends with what it has"
        );
        let mut answered = started.to_vec();
        answered.extend([(50, Notice("bash_1")), (52, Text("R1-DONE"))]);
        assert_eq!(mhc_verdict("r1-app", 0, &answered, 53), finished("R1-DONE"));
        // Live on 3210bc39 (nirvana sps-v5-g, g1-bg): the reply to its own notice is the answer,
        // not the text that said the work went to the background; that text comes first in the
        // same reply, in the order it was written.
        let interim = [
            (0, User("g1-bg")),
            (3, Tool),
            (4, Custody("open", "bash_1")),
            (
                6,
                Text("The command is running in the background as bash_1."),
            ),
            (33, Custody("passive", "bash_1")),
            (33, Notice("bash_1")),
            (35, Text("G1-BG-DONE")),
        ];
        assert_eq!(
            mhc_verdict("g1-bg", 0, &interim, 36),
            finished("The command is running in the background as bash_1.\n\nG1-BG-DONE")
        );
        let TurnVerdict::Settle(TurnResult::Finished { text, .. }) =
            mhc_verdict("g1-bg", 0, &interim, 36)
        else {
            panic!("g1-bg settles");
        };
        assert!(
            text.ends_with("\n\nG1-BG-DONE"),
            "the answer stays the reply to its notice"
        );
    }

    #[test]
    fn a_notice_naming_no_known_work_never_closes_a_message() {
        use Mhc::*;
        let rows = [
            (0, User("ping")),
            (2, Tool),
            (4, Notice("bash_9")),
            (5, Text("STRAY")),
        ];
        assert_eq!(
            mhc_verdict("ping", 0, &rows, 6),
            TurnVerdict::Pending(TurnResult::Running)
        );
        let work = work_entries(Kind::Omo, mhc(&rows).as_bytes()).unwrap();
        assert_eq!(text_owners(&work)[0].owner, TextOwner::Unmatched);
        assert_eq!(
            mhc_verdict("ping", 0, &rows, 1 + BACKGROUND_REPLY_BOUND_MS / 1000),
            TurnVerdict::Settle(TurnResult::Unknown {
                reason: Some(BACKGROUND_REPLY_LAPSED.to_string())
            })
        );
    }

    // Live on e58231ab (nirvana sps-v5-g, g1-d): maho answered G1D, then the notice of the shell
    // it had moved to the background woke it and it wrote NO_REPLY. The row's answer is G1D.
    #[test]
    fn a_silent_reply_to_its_own_notice_does_not_replace_the_answer_to_the_message() {
        use Mhc::*;
        let rows = [
            (0, User("g1-d")),
            (2, Tool),
            (7, Custody("open", "bash_2")),
            (8, Text("G1D")),
            (17, Custody("passive", "bash_2")),
            (17, Notice("bash_2")),
            (19, Text("NO_REPLY")),
        ];
        assert_eq!(
            mhc_verdict("g1-d", 0, &rows[..4], 9),
            TurnVerdict::Pending(TurnResult::Running)
        );
        assert_eq!(mhc_verdict("g1-d", 0, &rows, 20), finished("G1D"));
    }

    #[test]
    fn without_background_work_the_located_answer_stands() {
        use Mhc::*;
        let rows = [(0, User("ping")), (2, Tool), (3, Text("pong"))];
        assert_eq!(mhc_verdict("ping", 0, &rows, 4), finished("pong"));
        assert_eq!(work_entries(Kind::Claude, b"{}"), None);
    }

    fn finished_result(text: &str) -> TurnResult {
        TurnResult::Finished {
            text: text.into(),
            truncated: false,
            usage: None,
        }
    }

    fn settled(id: &str, result: TurnResult) -> TurnRecord {
        let mut held = record(id, "s", id);
        held.settled = Some(result);
        held
    }

    #[test]
    fn a_reply_that_comes_after_its_message_settled_is_a_later_answer_of_that_message() {
        use Mhc::*;
        // "run sleep 40 then tell me DONE": the wait for bash_1's notice lapsed and the message
        // finished with NO_REPLY; the agent's own turn on the notice says DONE afterwards.
        let bound = u32::try_from(BACKGROUND_REPLY_BOUND_MS / 1000).unwrap();
        let rows = [
            (0, User("run sleep then DONE")),
            (3, Tool),
            (9, Custody("open", "bash_1")),
            (11, Text("NO_REPLY")),
            (11 + bound + 30, Custody("passive", "bash_1")),
            (11 + bound + 30, Notice("bash_1")),
            (11 + bound + 32, Text("DONE")),
        ];
        let work = work_entries(Kind::Omo, mhc(&rows).as_bytes()).unwrap();
        let lapsed = settled("r1", finished_result("NO_REPLY"));
        let later = later_answers(&work, &[(0, &lapsed)]);
        assert_eq!(
            later,
            [LaterAnswer {
                text: "DONE".into(),
                at_ms: 1_798_582_500_000 + u64::from(11 + bound + 32) * 1000,
                after_ms: Some(1_798_582_500_000 + 11_000),
                request_id: Some("r1".into()),
            }]
        );
        // Answered within the bound, the message finished with DONE: nothing comes later.
        let answered = settled("r1", finished_result("DONE"));
        assert!(later_answers(&work, &[(0, &answered)]).is_empty());
        // A stopped message has none, and one still running carries its own reply.
        assert!(later_answers(&work, &[(0, &settled("r1", TurnResult::Stopped))]).is_empty());
        assert!(later_answers(&work, &[(0, &record("r1", "s", "r1"))]).is_empty());
        // Typed by someone else, the turn is not any message's answer.
        assert!(later_answers(&work, &[]).is_empty());
    }

    #[test]
    fn a_message_answers_with_its_earlier_texts_first_in_the_order_they_were_written() {
        use Mhc::*;
        // sps-fix3-answers round 3: "run sleep 40 then tell me DONE" said "it runs, I will tell
        // you" first; the row took DONE and the earlier text came after it, a stale promise below
        // the result.
        let rows = [
            (0, User("run sleep then DONE")),
            (3, Tool),
            (9, Custody("open", "bash_1")),
            (11, Text("bash_1 runs; I will tell you when it ends")),
            (50, Custody("passive", "bash_1")),
            (50, Notice("bash_1")),
            (52, Text("DONE")),
        ];
        let both = "bash_1 runs; I will tell you when it ends\n\nDONE";
        assert_eq!(
            mhc_verdict("run sleep then DONE", 0, &rows, 53),
            finished(both)
        );
        let work = work_entries(Kind::Omo, mhc(&rows).as_bytes()).unwrap();
        let answered = settled("r1", finished_result(both));
        assert!(
            later_answers(&work, &[(0, &answered)]).is_empty(),
            "the earlier text went out with the answer, in front of it"
        );

        // A silence before the answer is left out; a message with one text is unchanged.
        let mut silent = rows;
        silent[3] = (11, Text("NO_REPLY"));
        assert_eq!(
            mhc_verdict("run sleep then DONE", 0, &silent, 53),
            finished("DONE")
        );
        let one = [(0, User("ping")), (2, Text("pong"))];
        assert_eq!(mhc_verdict("ping", 0, &one, 3), finished("pong"));
    }

    #[test]
    fn the_length_limit_leaves_out_the_earlier_texts_before_it_cuts_the_answer() {
        // Room for "new" and its blank line, not for "old" as well.
        let answer = "a".repeat(MAX_TURN_RESULT_TEXT_CHARS - 8);
        let fits = composed(&["old", "new"], &answer);
        assert_eq!(fits.text, format!("new\n\n{answer}"));
        assert!(fits.truncated);
        let long = "b".repeat(MAX_TURN_RESULT_TEXT_CHARS + 5);
        let cut = composed(&["old"], &long);
        assert_eq!(cut.text, "b".repeat(MAX_TURN_RESULT_TEXT_CHARS));
        assert!(cut.truncated);
        let whole = composed(&["old"], "new");
        assert_eq!(whole.text, "old\n\nnew");
        assert!(!whole.truncated);
    }

    #[test]
    fn a_reply_to_a_notice_no_message_explains_goes_to_the_last_message() {
        use Mhc::*;
        let rows = [
            (0, User("ping")),
            (2, Text("pong")),
            (40, Notice("bash_9")),
            (42, Text("STRAY")),
        ];
        let work = work_entries(Kind::Omo, mhc(&rows).as_bytes()).unwrap();
        let ping = settled("ping", finished_result("pong"));
        let later = later_answers(&work, &[(0, &ping)]);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].text, "STRAY");
        assert_eq!(later[0].request_id, None);
        assert_eq!(later[0].after_ms, Some(1_798_582_500_000 + 2_000));
    }

    fn made_at(id: &str, created_at_ms: u64) -> TurnRecord {
        TurnRecord {
            request_id: id.to_string(),
            session_id: "pane".to_string(),
            agent: String::new(),
            text: "do it".to_string(),
            recorded_by: "run".to_string(),
            typed: None,
            settled: None,
            alias: None,
            published: false,
            created_at_ms,
        }
    }

    const HOUR_MS: u64 = 60 * 60 * 1000;

    #[test]
    fn a_closed_id_is_refused_afterwards_also_by_a_reopened_store() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("turns.json");
        let mut store = TurnResultStore::open(path.clone()).expect("open");
        let later = now_ms() + HOUR_MS;

        assert_eq!(
            store.close("r1", 1_000, later).expect("close"),
            Closing::Closed
        );
        let mut store = TurnResultStore::open(path).expect("reopen");

        assert_eq!(
            store.close("r1", 1_000, later).expect("again"),
            Closing::Closed
        );
        assert!(matches!(
            store.record(made_at("r1", later)),
            Err(TurnStoreError::Closed)
        ));
        assert!(matches!(
            store.record(made_at("r1:prompt", later)),
            Err(TurnStoreError::Closed)
        ));
    }

    #[test]
    fn a_recorded_message_is_held_and_never_closed() {
        let dir = tempfile::tempdir().expect("dir");
        let mut store = TurnResultStore::open(dir.path().join("turns.json")).expect("open");
        store.record(made_at("r1:prompt", 10)).expect("record");

        let found = store.close("r1", 0, now_ms() + HOUR_MS).expect("close");

        assert!(matches!(found, Closing::Held(held) if held.request_id == "r1:prompt"));
    }

    #[test]
    fn a_store_that_cannot_know_answers_unknown() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("turns.json");
        // New after the send.
        let mut store = TurnResultStore::open(path.clone()).expect("open");
        assert_eq!(
            store.close("old", HOUR_MS, now_ms()).expect("new"),
            Closing::Unknown
        );
        // Unreadable, so moved aside.
        std::fs::write(&path, b"not json").expect("write");
        let mut store = TurnResultStore::open(path).expect("reopen");
        assert_eq!(
            store.close("old", HOUR_MS, now_ms()).expect("corrupt"),
            Closing::Unknown
        );
    }

    #[test]
    fn a_dropped_record_never_reads_as_not_received() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("turns.json");
        let mut store = TurnResultStore::open(path.clone()).expect("open");
        let sent = now_ms() + HOUR_MS;
        store.record(made_at("first", sent)).expect("record");
        for index in 0..MAX_RECORDS as u64 {
            store
                .record(made_at(&format!("r{index}"), sent + 1 + index))
                .expect("fill");
        }
        assert!(store.get("first").is_none());

        let mut store = TurnResultStore::open(path).expect("restart");
        let found = store.close("first", 5_000, sent + 5_000).expect("close");

        assert_eq!(found, Closing::Unknown);
    }
}
