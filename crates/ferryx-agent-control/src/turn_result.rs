//! The result of one delivered message: the durable request record and the rules that match it
//! to a turn of the provider's transcript.
//!
//! Transcripts are parsed by the reference-chat readers; this module only looks at the turns they
//! return. Every rule prefers [`TurnResult::Unknown`] over a reply that may belong to another
//! message: the request's user turn must be the only one stamped at or after the moment it was
//! typed, and only the agent's own record of the turn's end makes it finished.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use ferryx_agent_control_proto::{
    classify_exit_without_report, ChildExitContext, TurnResult, MAX_TURN_RESULT_MESSAGE_CHARS,
    MAX_TURN_RESULT_TEXT_CHARS, TURN_RESULT_AGENT_EXITED_CODE,
};
use ferryx_remote_chat::types::{
    ReferencePart, ReferenceTextPhase, ReferenceTurn, ReferenceTurnRole,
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
        ..
    }) = located
    {
        let closed = ended || !evidence.working || evidence.agent_gone;
        if evidence.end == Some(TurnEnd::Completed) && closed {
            return TurnVerdict::Settle(TurnResult::Finished {
                text,
                truncated,
                usage,
            });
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

#[derive(Debug, thiserror::Error)]
pub enum TurnStoreError {
    #[error("the request id already names another message")]
    RequestConflict,
    #[error("the turn result store failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("the turn result store is corrupt: {0}")]
    Corrupt(#[from] serde_json::Error),
}

#[derive(Default, Serialize, Deserialize)]
struct Persisted {
    records: Vec<TurnRecord>,
}

/// The durable request records of one daemon. Blocking: every change is written before it returns,
/// and a failed write leaves the records as they were.
pub struct TurnResultStore {
    path: PathBuf,
    records: HashMap<String, TurnRecord>,
}

impl TurnResultStore {
    /// Opens the store. A file that cannot be read or parsed is moved aside, logged, and a
    /// fresh store takes its place; only a file that cannot be moved aside is an error.
    pub fn open(path: PathBuf) -> Result<Self, TurnStoreError> {
        let read = std::fs::read(&path).and_then(|raw| {
            serde_json::from_slice::<Persisted>(&raw)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        });
        let records = match read {
            Ok(persisted) => persisted.records,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                let mut aside = path.as_os_str().to_os_string();
                let stamp = OffsetDateTime::now_utc().unix_timestamp_nanos();
                aside.push(format!(".corrupt-{stamp}"));
                std::fs::rename(&path, &aside)?;
                tracing::error!(%error, "the turn result store was unreadable and was moved aside");
                Vec::new()
            }
        };
        let records = records
            .into_iter()
            .map(|record| (record.request_id.clone(), record))
            .collect();
        Ok(Self { path, records })
    }

    pub fn get(&self, request_id: &str) -> Option<&TurnRecord> {
        self.records.get(request_id).or_else(|| {
            self.records
                .values()
                .find(|record| record.alias.as_deref() == Some(request_id))
        })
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
        self.change(|records| {
            records.insert(record.request_id.clone(), record);
            evict(records);
        })?;
        Ok(previous)
    }

    /// Names the pane of a record written before its pane existed. A message that was never typed
    /// starts over on the pane named now; one that was (or may have been) typed keeps its pane.
    pub fn attach(&mut self, request_id: &str, session_id: &str) -> Result<(), TurnStoreError> {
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

    fn change(
        &mut self,
        apply: impl FnOnce(&mut HashMap<String, TurnRecord>),
    ) -> Result<(), TurnStoreError> {
        let mut records = self.records.clone();
        apply(&mut records);
        write_records(&self.path, &records)?;
        self.records = records;
        Ok(())
    }
}

fn evict(records: &mut HashMap<String, TurnRecord>) {
    while records.len() > MAX_RECORDS {
        let oldest = records
            .values()
            .min_by_key(|record| (record.settled.is_none(), record.created_at_ms))
            .map(|record| record.request_id.clone());
        match oldest {
            Some(id) => records.remove(&id),
            None => break,
        };
    }
}

/// The records hold message and reply text, so the file is private to the owner.
fn write_records(path: &Path, records: &HashMap<String, TurnRecord>) -> Result<(), TurnStoreError> {
    let payload = serde_json::to_vec(&Persisted {
        records: records.values().cloned().collect(),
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
}
