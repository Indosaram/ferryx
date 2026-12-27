//! The hub-owned record of one supervised project (supervisor-project-assistant todo 1).
//!
//! An entry is a dated, sourced judgment or decision: a goal, decision, blocker, risk or note,
//! with the evidence refs it rests on. Live git/PR/CI/session facts are never stored here; a wake
//! re-reads them and [`render_block`] labels the record as notes those facts override. An entry is
//! never deleted and its text is never rewritten: it is closed ([`close`]) or replaced by a newer
//! entry ([`supersede`]). Every value is validated here, before anything is written, so a caller
//! holding unchecked text (a parsed model directive) cannot store an invalid entry.
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::Deserialize;
use sqlx::{SqliteConnection, SqlitePool};

use super::panel_contract::FleetSession;
use super::SupervisorError;
use crate::storage::WriteTx;

/// Most entries one listing returns: the newest ones.
pub const MAX_LISTED: usize = 40;
pub const MAX_TEXT_CHARS: usize = 2000;
pub const MAX_EVIDENCE_REFS: usize = 8;
pub const MAX_EVIDENCE_REF_CHARS: usize = 512;
/// How long a closed entry keeps a matching new finding from being raised again.
pub const CLOSED_LIKE_DAYS: i64 = 30;
/// The first line of every [`render_block`].
pub const BLOCK_HEADER: &str = "Notes, not facts: the live section of this message overrides them.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Goal,
    Decision,
    Blocker,
    Risk,
    Note,
}

impl Kind {
    const ALL: [Kind; 5] = [
        Kind::Goal,
        Kind::Decision,
        Kind::Blocker,
        Kind::Risk,
        Kind::Note,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Goal => "goal",
            Kind::Decision => "decision",
            Kind::Blocker => "blocker",
            Kind::Risk => "risk",
            Kind::Note => "note",
        }
    }

    pub fn parse(value: &str) -> Result<Self, SupervisorError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| SupervisorError::Unknown {
                kind: "record kind",
                value: value.to_string(),
            })
    }
}

/// Where an entry's content came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The owner said it; only an [`Origin::OwnerAuthored`] write may claim it.
    Owner,
    /// Read from live facts.
    Observed,
    /// The supervisor's own judgment.
    Inferred,
}

impl Source {
    const ALL: [Source; 3] = [Source::Owner, Source::Observed, Source::Inferred];

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Owner => "owner",
            Source::Observed => "observed",
            Source::Inferred => "inferred",
        }
    }

    pub fn parse(value: &str) -> Result<Self, SupervisorError> {
        Self::ALL
            .into_iter()
            .find(|source| source.as_str() == value)
            .ok_or_else(|| SupervisorError::Unknown {
                kind: "record source",
                value: value.to_string(),
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Done,
    Declined,
    /// Set only by [`supersede`].
    Superseded,
}

impl CloseReason {
    const ALL: [CloseReason; 3] = [
        CloseReason::Done,
        CloseReason::Declined,
        CloseReason::Superseded,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CloseReason::Done => "done",
            CloseReason::Declined => "declined",
            CloseReason::Superseded => "superseded",
        }
    }

    pub fn parse(value: &str) -> Result<Self, SupervisorError> {
        Self::ALL
            .into_iter()
            .find(|reason| reason.as_str() == value)
            .ok_or_else(|| SupervisorError::Unknown {
                kind: "record close reason",
                value: value.to_string(),
            })
    }
}

/// Who is writing. An `owner` entry is accepted only from a turn carrying the owner's own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    OwnerAuthored,
    Hub,
}

/// An entry as a caller proposes it, unvalidated: `kind` and `source` are the stored names.
#[derive(Debug, Clone, Copy)]
pub struct NewEntry<'a> {
    pub project_id: &'a str,
    pub kind: &'a str,
    pub text: &'a str,
    pub source: &'a str,
    pub evidence: &'a [String],
    pub follow_up_at: Option<DateTime<Utc>>,
}

/// A stored entry; its short id is `R<id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: i64,
    pub project_id: String,
    pub kind: Kind,
    pub text: String,
    pub source: Source,
    pub evidence: Vec<String>,
    pub evidence_key: Option<String>,
    pub observed_at: DateTime<Utc>,
    pub follow_up_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    pub close_reason: Option<CloseReason>,
    pub superseded_by: Option<i64>,
}

/// Records a new open entry observed at `now` and returns its id.
pub async fn add(
    pool: &SqlitePool,
    entry: &NewEntry<'_>,
    origin: Origin,
    now: DateTime<Utc>,
) -> Result<i64, SupervisorError> {
    let valid = validate(entry, origin)?;
    let mut tx = pool.begin_write().await?;
    let id = insert(&mut tx, entry.project_id, &valid, now).await?;
    tx.commit().await?;
    Ok(id)
}

/// Closes the open entry `id` of `project_id` as done or declined.
pub async fn close(
    pool: &SqlitePool,
    project_id: &str,
    id: i64,
    reason: CloseReason,
    now: DateTime<Utc>,
) -> Result<(), SupervisorError> {
    if reason == CloseReason::Superseded {
        return Err(SupervisorError::Invalid(format!(
            "R{id} is superseded only by a replacement entry"
        )));
    }
    let mut tx = pool.begin_write().await?;
    require_open(&mut tx, project_id, id).await?;
    mark_closed(&mut tx, id, reason, None, now).await?;
    tx.commit().await?;
    Ok(())
}

/// Replaces the open entry `old_id` with `replacement` (same project): the replacement is
/// recorded and the old entry is closed as superseded by it. Returns the replacement's id.
pub async fn supersede(
    pool: &SqlitePool,
    old_id: i64,
    replacement: &NewEntry<'_>,
    origin: Origin,
    now: DateTime<Utc>,
) -> Result<i64, SupervisorError> {
    let valid = validate(replacement, origin)?;
    let mut tx = pool.begin_write().await?;
    require_open(&mut tx, replacement.project_id, old_id).await?;
    let id = insert(&mut tx, replacement.project_id, &valid, now).await?;
    mark_closed(&mut tx, old_id, CloseReason::Superseded, Some(id), now).await?;
    tx.commit().await?;
    Ok(id)
}

/// The open entries of `project_id`, newest first, at most [`MAX_LISTED`].
pub async fn open_entries(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<Vec<Entry>, SupervisorError> {
    let rows: Vec<EntryRow> = sqlx::query_as(
        "SELECT id, project_id, kind, text, source, evidence_json, evidence_key,
                observed_at, follow_up_at, closed_at, close_reason, superseded_by
           FROM supervisor_project_record
          WHERE project_id = ? AND closed_at IS NULL
          ORDER BY observed_at DESC, id DESC
          LIMIT ?",
    )
    .bind(project_id)
    .bind(MAX_LISTED as i64)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(entry_from).collect()
}

/// The entries of `project_id` closed in the `days` before `now`, most recently closed first,
/// at most [`MAX_LISTED`].
pub async fn recently_closed(
    pool: &SqlitePool,
    project_id: &str,
    days: i64,
    now: DateTime<Utc>,
) -> Result<Vec<Entry>, SupervisorError> {
    let rows: Vec<EntryRow> = sqlx::query_as(
        "SELECT id, project_id, kind, text, source, evidence_json, evidence_key,
                observed_at, follow_up_at, closed_at, close_reason, superseded_by
           FROM supervisor_project_record
          WHERE project_id = ? AND closed_at >= ?
          ORDER BY closed_at DESC, id DESC
          LIMIT ?",
    )
    .bind(project_id)
    .bind(stamp(now - Duration::days(days)))
    .bind(MAX_LISTED as i64)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(entry_from).collect()
}

/// The record block of a wake message: [`BLOCK_HEADER`], then one line per open entry,
/// `R<id> [kind|source|YYYY-MM-DD] text (evidence)`, newest first.
pub async fn render_block(pool: &SqlitePool, project_id: &str) -> Result<String, SupervisorError> {
    let mut block = String::from(BLOCK_HEADER);
    for entry in open_entries(pool, project_id).await? {
        block.push('\n');
        block.push_str(&format!(
            "R{} [{}|{}|{}] {}",
            entry.id,
            entry.kind.as_str(),
            entry.source.as_str(),
            entry.observed_at.format("%Y-%m-%d"),
            one_line(&entry.text)
        ));
        if !entry.evidence.is_empty() {
            block.push_str(&format!(" ({})", entry.evidence.join(", ")));
        }
    }
    Ok(block)
}

/// Whether a finding was already closed in the [`CLOSED_LIKE_DAYS`] before `now`: an entry of the
/// same kind closed as done or declined has the same evidence key (from [`evidence_key`]), however
/// reworded, or the same text after [`normalize_text`]. An entry closed as superseded was replaced,
/// not finished, so it never counts: its replacement carries the item on.
pub async fn is_closed_like(
    pool: &SqlitePool,
    project_id: &str,
    kind: Kind,
    text: &str,
    evidence_key: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool, SupervisorError> {
    let keys: Vec<String> = evidence_key.map(str::to_owned).into_iter().collect();
    closed_like(
        &mut *pool.acquire().await?,
        project_id,
        kind,
        text,
        &keys,
        now,
    )
    .await
}

/// Whether a finding of `kind` with `text`, citing the evidence keys `keys` (each from
/// [`evidence_key`]), is closed for `project_id` in the [`CLOSED_LIKE_DAYS`] before `now`, so it
/// is neither said nor recorded again: an entry of any kind the owner declined has one of `keys`
/// as its evidence key, or an entry of `kind` closed as done or declined has one of `keys` or the
/// same text after [`normalize_text`] ([`is_closed_like`]). Wake delivery and [`apply`] both
/// judge by it.
pub async fn is_closed_finding(
    conn: &mut SqliteConnection,
    project_id: &str,
    kind: Kind,
    text: &str,
    keys: &[String],
    now: DateTime<Utc>,
) -> Result<bool, SupervisorError> {
    let since = stamp(now - Duration::days(CLOSED_LIKE_DAYS));
    for key in keys {
        let declined: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_project_record
                 WHERE project_id = ? AND evidence_key = ? AND closed_at >= ?
                   AND close_reason = 'declined')",
        )
        .bind(project_id)
        .bind(key)
        .bind(&since)
        .fetch_one(&mut *conn)
        .await?;
        if declined {
            return Ok(true);
        }
    }
    closed_like(conn, project_id, kind, text, keys, now).await
}

/// The [`is_closed_like`] rule for any of `keys` (text only when `keys` is empty).
async fn closed_like(
    conn: &mut SqliteConnection,
    project_id: &str,
    kind: Kind,
    text: &str,
    keys: &[String],
    now: DateTime<Utc>,
) -> Result<bool, SupervisorError> {
    let closed: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT text, evidence_key FROM supervisor_project_record
          WHERE project_id = ? AND kind = ? AND closed_at >= ?
            AND close_reason IS NOT 'superseded'",
    )
    .bind(project_id)
    .bind(kind.as_str())
    .bind(stamp(now - Duration::days(CLOSED_LIKE_DAYS)))
    .fetch_all(&mut *conn)
    .await?;
    let text = normalize_text(text);
    Ok(closed.iter().any(|(closed_text, closed_key)| {
        closed_key
            .as_ref()
            .is_some_and(|closed_key| keys.contains(closed_key))
            || normalize_text(closed_text) == text
    }))
}

/// The comparable form of an evidence ref, or `None` for a ref of no known shape:
/// `session:<host>/<id>`, `goal:<id>`, `pr:<repo>#<n>`, `branch:<project>/<name>`. Prefixes,
/// hosts, goal ids and PR repositories compare case-insensitively; a PR number compares as a
/// number; session ids, projects and branch names keep their case.
pub fn evidence_key(raw: &str) -> Option<String> {
    let (prefix, rest) = raw.trim().split_once(':')?;
    let rest = rest.trim();
    let key = match prefix.trim().to_ascii_lowercase().as_str() {
        "session" => {
            let (host, id) = parts(rest.split_once('/')?)?;
            format!("session:{}/{id}", host.to_ascii_lowercase())
        }
        "goal" if !rest.is_empty() => format!("goal:{}", rest.to_ascii_lowercase()),
        "pr" => {
            let (repo, number) = parts(rest.rsplit_once('#')?)?;
            let number: u64 = number.parse().ok()?;
            format!("pr:{}#{number}", repo.to_ascii_lowercase())
        }
        "branch" => {
            let (project, name) = parts(rest.split_once('/')?)?;
            format!("branch:{project}/{name}")
        }
        _ => return None,
    };
    Some(key)
}

/// Text compared for sameness: lowercase words, punctuation and spacing ignored.
pub fn normalize_text(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The opening of a record directive block in a supervisor reply.
pub const RECORD_FENCE: &str = "```ferryx-record";
/// Most evidence refs one added entry of a directive block may carry.
pub const MAX_DIRECTIVE_EVIDENCE: usize = 5;
/// The first line of every [`project_picture`].
pub const PICTURE_HEADER: &str = "Project picture";
/// Longest [`project_picture`].
pub const MAX_PICTURE_CHARS: usize = 4_000;
/// How far back a [`project_picture`] lists closed entries.
pub const PICTURE_CLOSED_DAYS: i64 = 14;
/// Most projects one owner message gets a picture of.
pub const MAX_PICTURES: usize = 3;

/// English verbs that dismiss the id list right after them (`Ignore R3`), closed as declined.
const DISMISS_VERBS_EN: [&str; 5] = ["ignore", "dismiss", "drop", "skip", "close"];
/// English copulas allowed between an id list and its predicate (`R3 is done`).
const COPULAS_EN: [&str; 4] = ["is", "are", "was", "were"];
/// English predicates of an id list (`R3 done`, `R3 is not needed`) and the reason each
/// closes with.
const PREDICATES_EN: [(&str, CloseReason); 8] = [
    ("done", CloseReason::Done),
    ("resolved", CloseReason::Done),
    ("fixed", CloseReason::Done),
    ("finished", CloseReason::Done),
    ("complete", CloseReason::Done),
    ("completed", CloseReason::Done),
    ("not needed", CloseReason::Declined),
    ("obsolete", CloseReason::Declined),
];
/// Korean stems that dismiss an id list (closed as declined), held by the one word after it
/// (`R3 무시해`, `R3는 필요없어`).
const DISMISS_KO: [&str; 2] = ["무시", "필요없"];
/// "Never mind": it dismisses only as that whole word (`R3 됐어`), since `해결됐어` ends the
/// same way.
const DISMISS_KO_ALONE: [&str; 2] = ["됐어", "됐어요"];
/// Korean stems that say an id list is finished (closed as done): past or settled forms only, so
/// a request such as `R3 해결해줘` closes nothing.
const DONE_KO: [&str; 5] = ["해결됐", "해결 됐", "해결했", "해결 했", "끝났"];
/// The one Korean particle an id list may take before its close word (`R3는 무시해`).
const PARTICLES_KO: [char; 7] = ['은', '는', '이', '가', '도', '을', '를'];
/// What may join the ids of one list (`R3, R4 and R5`, `R3랑 R4`); nothing else may sit
/// between them.
const LIST_JOINERS: [&str; 8] = [",", "and", "or", "와", "과", "랑", "하고", "및"];
/// Words that negate a sentence, so it closes nothing (`R3 is not done`, `R3 무시하지 마`).
/// English words match whole words; `not needed` is a close predicate, not a negation.
const NEGATION_EN: [&str; 15] = [
    "not",
    "no",
    "never",
    "don't",
    "dont",
    "doesn't",
    "isn't",
    "isnt",
    "aren't",
    "wasn't",
    "won't",
    "can't",
    "cannot",
    "shouldn't",
    "haven't",
];
/// Korean negations matched anywhere in the sentence.
const NEGATION_KO: [&str; 6] = ["않", "지 마", "지마", "지 말", "지말", "아니"];
/// Korean negations matched as a whole word (`안 끝났어`, `무시 마`).
const NEGATION_KO_WORDS: [&str; 7] = ["안", "못", "마", "마라", "마요", "말고", "말아"];
/// A word that starts with 안/못 negates when one of these follows (`안됐어`, `못끝냈어`).
const NEGATED_KO_VERBS: [&str; 5] = ["됐", "돼", "되", "끝", "해"];
/// English question, conditional and temporal words: a sentence holding one anywhere closes
/// nothing (`tell me when R3 is done`, `Ignore R3 if CI passes`).
const VETO_EN: [&str; 14] = [
    "what", "how", "why", "when", "where", "which", "who", "whether", "if", "once", "until",
    "unless", "after", "before",
];
/// Korean conditional, wish and question endings: a sentence with a word ending in one closes
/// nothing (`R3 끝났으면`, `무시하거든`, `해결됐기를`, `끝났나요`, `해결됐니`, `끝났나`, `됐냐`,
/// `끝났을까`, `됐는지`, `끝났지요`, `됐죠`). A phone question often has no `?`.
const VETO_KO_ENDINGS: [&str; 12] = [
    "면", "거든", "기를", "나요", "니", "나", "냐", "까", "까요", "는지", "지요", "죠",
];

/// Record changes a wake reply asked for, parsed and shape-checked; [`apply`] validates them
/// against the store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Directives {
    pub add: Vec<Addition>,
    pub close: Vec<Closing>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Addition {
    /// The stored kind name, checked by [`apply`].
    pub kind: String,
    pub text: String,
    /// `observed` or `inferred`: a reply never speaks for the owner.
    pub source: Source,
    pub evidence: Vec<String>,
    pub follow_up_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closing {
    pub id: i64,
    /// `done` or `superseded`: only the owner declines.
    pub reason: CloseReason,
}

/// What [`apply`] wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub added: Vec<i64>,
    pub closed: Vec<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDirectives {
    #[serde(default)]
    add: Vec<RawAddition>,
    #[serde(default)]
    close: Vec<RawClosing>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawAddition {
    kind: String,
    text: String,
    source: RawSource,
    #[serde(default)]
    evidence: Vec<String>,
    #[serde(default)]
    follow_up_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum RawSource {
    Observed,
    Inferred,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClosing {
    id: String,
    reason: RawReason,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum RawReason {
    Done,
    Superseded,
}

/// One record block of a reply: its byte range and, when it is closed, its body.
struct Block<'a> {
    start: usize,
    end: usize,
    body: Option<&'a str>,
}

/// Every record block of `text`, in order. A block opens at [`RECORD_FENCE`] and closes at the
/// next line starting with three backticks; one that never closes runs to the end of `text`.
fn record_blocks(text: &str) -> Vec<Block<'_>> {
    let mut blocks = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find(RECORD_FENCE) {
        let start = from + found;
        let Some(line_end) = text[start..].find('\n').map(|at| start + at + 1) else {
            blocks.push(Block {
                start,
                end: text.len(),
                body: None,
            });
            break;
        };
        let closing = text[line_end..]
            .match_indices("```")
            .map(|(at, _)| line_end + at)
            .find(|&at| at == line_end || text.as_bytes()[at - 1] == b'\n');
        let Some(close) = closing else {
            blocks.push(Block {
                start,
                end: text.len(),
                body: None,
            });
            break;
        };
        let end = text[close..]
            .find('\n')
            .map_or(text.len(), |at| close + at + 1);
        blocks.push(Block {
            start,
            end,
            body: Some(&text[line_end..close]),
        });
        from = end;
    }
    blocks
}

/// `text` without any record block, closed or not; text without one is returned unchanged.
pub fn strip_record_blocks(text: &str) -> String {
    let blocks = record_blocks(text);
    if blocks.is_empty() {
        return text.to_owned();
    }
    let mut kept = String::with_capacity(text.len());
    let mut from = 0;
    for block in &blocks {
        kept.push_str(&text[from..block.start]);
        from = block.end;
    }
    kept.push_str(&text[from..]);
    kept.trim_end().to_owned()
}

/// A wake reply without its record blocks, and the directives of its one closed block. A reply
/// with more than one block, an unclosed block or a malformed one applies nothing; each case is
/// logged.
pub fn take_directives(reply: &str) -> (String, Option<Directives>) {
    let blocks = record_blocks(reply);
    let text = strip_record_blocks(reply);
    let directives = match blocks.as_slice() {
        [] => None,
        [Block {
            body: Some(body), ..
        }] => match parse_directives(body) {
            Ok(directives) => Some(directives),
            Err(error) => {
                tracing::warn!(%error, "a malformed record block was dropped");
                None
            }
        },
        [_] => {
            tracing::warn!("an unclosed record block was dropped");
            None
        }
        more => {
            tracing::warn!(
                blocks = more.len(),
                "a reply with several record blocks applied none"
            );
            None
        }
    };
    (text, directives)
}

fn parse_directives(body: &str) -> Result<Directives, String> {
    let raw: RawDirectives =
        serde_json::from_str(body.trim()).map_err(|error| error.to_string())?;
    let mut add = Vec::with_capacity(raw.add.len());
    for entry in raw.add {
        if entry.evidence.len() > MAX_DIRECTIVE_EVIDENCE {
            return Err(format!(
                "an added entry carries at most {MAX_DIRECTIVE_EVIDENCE} evidence refs"
            ));
        }
        let follow_up_at = entry
            .follow_up_at
            .map(|at| {
                DateTime::parse_from_rfc3339(&at)
                    .map(|at| at.with_timezone(&Utc))
                    .map_err(|error| format!("followUpAt {at:?}: {error}"))
            })
            .transpose()?;
        add.push(Addition {
            kind: entry.kind,
            text: entry.text,
            source: match entry.source {
                RawSource::Observed => Source::Observed,
                RawSource::Inferred => Source::Inferred,
            },
            evidence: entry.evidence,
            follow_up_at,
        });
    }
    let mut close = Vec::with_capacity(raw.close.len());
    for entry in raw.close {
        let id =
            parse_record_id(&entry.id).ok_or_else(|| format!("bad record id {:?}", entry.id))?;
        close.push(Closing {
            id,
            reason: match entry.reason {
                RawReason::Done => CloseReason::Done,
                RawReason::Superseded => CloseReason::Superseded,
            },
        });
    }
    Ok(Directives { add, close })
}

/// The number of a short id `R<n>`.
fn parse_record_id(id: &str) -> Option<i64> {
    let digits = id.strip_prefix('R')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|id| *id > 0)
}

/// Writes `directives` for `project_id` at `now`, all or nothing: every closed id must be an
/// open entry of that project and every added entry must validate, or nothing is written. An
/// added entry is skipped when its kind and text equal an open entry of the project (one a
/// repeated reply already added), or when the record already closed it ([`is_closed_finding`]
/// over the keys of all its evidence refs, judged before this reply's own closes, so a
/// replacement for an entry it closes is still added): a finding the owner declined or that was
/// closed in the last [`CLOSED_LIKE_DAYS`] never comes back as an open entry through a wake.
/// An owner-authored [`add`] is not judged this way.
pub async fn apply(
    pool: &SqlitePool,
    project_id: &str,
    directives: &Directives,
    now: DateTime<Utc>,
) -> Result<Applied, SupervisorError> {
    let mut valid = Vec::with_capacity(directives.add.len());
    for addition in &directives.add {
        let entry = NewEntry {
            project_id,
            kind: &addition.kind,
            text: &addition.text,
            source: addition.source.as_str(),
            evidence: &addition.evidence,
            follow_up_at: addition.follow_up_at,
        };
        valid.push(validate(&entry, Origin::Hub)?);
    }
    let mut applied = Applied::default();
    let mut tx = pool.begin_write().await?;
    let mut closed = Vec::with_capacity(valid.len());
    for entry in &valid {
        let keys: Vec<String> = entry
            .evidence
            .iter()
            .filter_map(|reference| evidence_key(reference))
            .collect();
        let was_closed =
            is_closed_finding(&mut tx, project_id, entry.kind, &entry.text, &keys, now).await?;
        closed.push(was_closed);
    }
    for closing in &directives.close {
        require_open(&mut tx, project_id, closing.id).await?;
        mark_closed(&mut tx, closing.id, closing.reason, None, now).await?;
        applied.closed.push(closing.id);
    }
    for (entry, closed) in valid.iter().zip(closed) {
        if closed {
            continue;
        }
        let repeated: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_project_record
                 WHERE project_id = ? AND kind = ? AND text = ? AND closed_at IS NULL)",
        )
        .bind(project_id)
        .bind(entry.kind.as_str())
        .bind(entry.text.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if repeated {
            continue;
        }
        applied
            .added
            .push(insert(&mut tx, project_id, entry, now).await?);
    }
    tx.commit().await?;
    Ok(applied)
}

/// Closes the open entries the owner's own words `owner_text` close, as `owner_closes` reads
/// them: a sentence that dismisses an id list (closed as declined) or calls it finished (closed
/// as done). Returns one line per closed entry, `Owner closed R12 (declined).` Call it only
/// with text the hub verified the owner wrote. The open check and the close share one write
/// transaction, so an id that is not an open entry, whether replayed or closed meanwhile by
/// another surface, is skipped and the closes around it still return their lines.
pub async fn owner_close(
    pool: &SqlitePool,
    owner_text: &str,
    now: DateTime<Utc>,
) -> Result<Vec<String>, SupervisorError> {
    let mut lines = Vec::new();
    for (id, reason) in owner_closes(owner_text) {
        let mut tx = pool.begin_write().await?;
        let open: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_project_record
                 WHERE id = ? AND closed_at IS NULL)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if !open {
            continue;
        }
        mark_closed(&mut tx, id, reason, None, now).await?;
        tx.commit().await?;
        lines.push(format!("Owner closed R{id} ({}).", reason.as_str()));
    }
    Ok(lines)
}

/// `message` with the lines of what [`owner_close`] closed for the owner's own words in front.
/// A failed close is logged and the message is sent as it is.
pub async fn owner_turn_message(
    pool: &SqlitePool,
    owner_text: &str,
    message: &str,
    now: DateTime<Utc>,
) -> String {
    match owner_close(pool, owner_text, now).await {
        Ok(lines) if !lines.is_empty() => format!("{}\n\n{message}", lines.join("\n")),
        Ok(_) => message.to_owned(),
        Err(error) => {
            tracing::warn!(%error, "the owner's record close was not applied");
            message.to_owned()
        }
    }
}

/// The entries `owner_text` closes, in order, once each. A close is permanent and has no reopen
/// path, so only a strict whitelist closes: a missed close costs less than a false one. Each
/// sentence (split at `.`, `!` and newlines) is judged on its own by [`sentence_closes`].
fn owner_closes(owner_text: &str) -> Vec<(i64, CloseReason)> {
    let mut closes: Vec<(i64, CloseReason)> = Vec::new();
    let sentences = owner_text.split(['.', '!', '\n']);
    for (ids, reason) in sentences.filter_map(sentence_closes) {
        for id in ids {
            if !closes.iter().any(|(seen, _)| *seen == id) {
                closes.push((id, reason));
            }
        }
    }
    closes
}

/// The id list one sentence closes and its reason. A [`vetoed`] sentence closes nothing. Any
/// other closes only when the whole sentence is one of these shapes around one [`id_list`]:
/// - `<verb> <ids>` with a [`DISMISS_VERBS_EN`] verb (`Ignore R3`, `dismiss R3 and R4`);
/// - `<ids> [is|are|was|were] <predicate>` with a [`PREDICATES_EN`] predicate (`R3, R4 done`);
/// - `<ids>[particle] <word>` where the one word holds a Korean close stem (`R3 무시해`,
///   `R3는 끝났어`).
fn sentence_closes(sentence: &str) -> Option<(Vec<i64>, CloseReason)> {
    let sentence = sentence.trim();
    // ASCII lowercasing keeps byte offsets, so positions in `lower` are positions in
    // `sentence`.
    let lower = sentence.to_ascii_lowercase();
    if vetoed(&lower) {
        return None;
    }
    let first = lower.split_whitespace().next()?;
    if DISMISS_VERBS_EN.contains(&first) {
        let after = sentence[first.len()..].trim_start();
        let (ids, end) = id_list(after)?;
        return after[end..]
            .trim()
            .is_empty()
            .then_some((ids, CloseReason::Declined));
    }
    let (ids, end) = id_list(sentence)?;
    let rest = &sentence[end..];
    predicate_en(rest)
        .or_else(|| close_word_ko(rest))
        .map(|reason| (ids, reason))
}

/// The id list `text` starts with and the byte length it spans: `R<n>` ids joined only by
/// [`LIST_JOINERS`] and whitespace (`R3`, `R3, R4 and R5`, `R3랑 R4`).
fn id_list(text: &str) -> Option<(Vec<i64>, usize)> {
    let (first, mut end) = record_id_at(text)?;
    let mut ids = vec![first];
    loop {
        let mut at = end;
        while let Some(len) = joiner_len(&text[at..]) {
            at += len;
        }
        let next = text[at..].trim_start();
        let found = if at > end { record_id_at(next) } else { None };
        match found {
            Some((id, len)) => {
                ids.push(id);
                end = text.len() - next.len() + len;
            }
            None => return Some((ids, end)),
        }
    }
}

/// The byte length of the [`LIST_JOINERS`] entry `text` starts with, after any whitespace; an
/// English one must be followed by whitespace (`and `, not `android`).
fn joiner_len(text: &str) -> Option<usize> {
    let joiner_text = text.trim_start();
    let gap = text.len() - joiner_text.len();
    LIST_JOINERS.iter().find_map(|joiner| {
        let start = joiner_text.get(..joiner.len())?;
        let english = joiner.bytes().all(|b| b.is_ascii_alphabetic());
        let ends = !english || joiner_text[joiner.len()..].starts_with(char::is_whitespace);
        let joined = start.eq_ignore_ascii_case(joiner) && ends;
        joined.then_some(gap + joiner.len())
    })
}

/// The short id `R<n>` (an uppercase `R`, ending at a word boundary) `text` starts with, and
/// its byte length.
fn record_id_at(text: &str) -> Option<(i64, usize)> {
    let digits = text.strip_prefix('R')?;
    let len = digits.bytes().take_while(u8::is_ascii_digit).count();
    let id = digits[..len].parse::<i64>().ok().filter(|id| *id > 0)?;
    let after = digits[len..].chars().next();
    boundary(after).then_some((id, 1 + len))
}

/// The reason of the English predicate that is all of `rest`, after an optional copula.
fn predicate_en(rest: &str) -> Option<CloseReason> {
    let lower = rest.to_ascii_lowercase();
    let mut words: Vec<&str> = lower.split_whitespace().collect();
    if words.first().is_some_and(|word| COPULAS_EN.contains(word)) {
        words.remove(0);
    }
    let predicate = words.join(" ");
    PREDICATES_EN
        .iter()
        .find(|(word, _)| *word == predicate)
        .map(|&(_, reason)| reason)
}

/// The reason of the Korean close word that is all of `rest`: at most one [`PARTICLES_KO`]
/// particle attached to the id list, then one word holding close stems of one reason.
fn close_word_ko(rest: &str) -> Option<CloseReason> {
    let word = rest.strip_prefix(PARTICLES_KO).unwrap_or(rest).trim();
    if DISMISS_KO_ALONE.contains(&word) {
        return Some(CloseReason::Declined);
    }
    let mut reasons = [
        (&DISMISS_KO[..], CloseReason::Declined),
        (&DONE_KO[..], CloseReason::Done),
    ]
    .into_iter()
    .filter(|(stems, _)| stems.iter().any(|stem| holds_in_one_word(word, stem)))
    .map(|(_, reason)| reason);
    match (reasons.next(), reasons.next()) {
        (Some(reason), None) => Some(reason),
        _ => None,
    }
}

/// Whether `word` holds `stem` with no whitespace before or after it, so the stem sits in one
/// word (a spaced stem such as `해결 됐` counts as that word).
fn holds_in_one_word(word: &str, stem: &str) -> bool {
    word.match_indices(stem).any(|(at, _)| {
        !word[..at].contains(char::is_whitespace)
            && !word[at + stem.len()..].contains(char::is_whitespace)
    })
}

/// Whether the sentence `lower` closes nothing whatever its shape: it holds a question mark, a
/// [`VETO_EN`] word, a word ending in a [`VETO_KO_ENDINGS`] ending or in `-(으)ㄹ까`, a word
/// starting with `때`, or a negation.
fn vetoed(lower: &str) -> bool {
    lower.contains(['?', '？'])
        || VETO_EN.iter().any(|word| has_word(lower, word))
        || lower.split_whitespace().map(trim_word).any(|word| {
            word.starts_with('때')
                || VETO_KO_ENDINGS.iter().any(|ending| word.ends_with(ending))
                || word
                    .strip_suffix('까')
                    .and_then(|stem| stem.chars().next_back())
                    .is_some_and(rieul_final)
        })
        || negates(lower)
}

/// Whether `c` is a Hangul syllable ending in ㄹ (`을`, `할`), as before `까`.
fn rieul_final(c: char) -> bool {
    ('가'..='힣').contains(&c) && (u32::from(c) - u32::from('가')) % 28 == 8
}

/// Whether the sentence `lower` is negated (`R3 is not done`, `R3 무시하지 마`, `R3 안 끝났어`).
fn negates(lower: &str) -> bool {
    let text = lower.replace('\u{2019}', "'").replace("not needed", "");
    NEGATION_EN.iter().any(|word| has_word(&text, word))
        || NEGATION_KO.iter().any(|stem| text.contains(stem))
        || text.split_whitespace().map(trim_word).any(|word| {
            NEGATION_KO_WORDS.contains(&word)
                || ["안", "못"].iter().any(|prefix| {
                    word.strip_prefix(prefix).is_some_and(|rest| {
                        NEGATED_KO_VERBS.iter().any(|verb| rest.starts_with(verb))
                    })
                })
        })
}

/// `word` without the punctuation around it.
fn trim_word(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '\u{2019}')
}

/// Whether `word` occurs in `lower` as a whole word (the secretary's names_proposal rule).
fn has_word(lower: &str, word: &str) -> bool {
    word_starts(lower, word).next().is_some()
}

/// Where `word` starts in `lower` as a whole word.
fn word_starts<'a>(lower: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    lower.match_indices(word).filter_map(move |(at, _)| {
        (boundary(lower[..at].chars().next_back())
            && boundary(lower[at + word.len()..].chars().next()))
        .then_some(at)
    })
}

fn boundary(c: Option<char>) -> bool {
    c.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '-')
}

/// The registered projects `message` names, by project name or repository basename as a whole
/// word, case-insensitive, at most [`MAX_PICTURES`], in name order.
pub async fn named_projects(
    pool: &SqlitePool,
    message: &str,
) -> Result<Vec<String>, SupervisorError> {
    let projects: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, name, repo_identity FROM supervisor_projects ORDER BY name, project_id",
    )
    .fetch_all(pool)
    .await?;
    let lower = message.to_lowercase();
    Ok(projects
        .into_iter()
        .filter(|(_, name, repo)| {
            let base = repo
                .trim_end_matches('/')
                .rsplit(['/', ':'])
                .next()
                .unwrap_or_default()
                .trim_end_matches(".git");
            [name.as_str(), base]
                .into_iter()
                .map(|word| word.trim().to_lowercase())
                .any(|word| !word.is_empty() && has_word(&lower, &word))
        })
        .map(|(project_id, ..)| project_id)
        .take(MAX_PICTURES)
        .collect())
}

/// The owner-facing picture of `project_id`: its live digest read now from `sessions`, its open
/// record ([`render_block`]) and the entries closed in the last [`PICTURE_CLOSED_DAYS`], at most
/// [`MAX_PICTURE_CHARS`]. `None` for a project that is not registered.
pub async fn project_picture(
    pool: &SqlitePool,
    sessions: &[FleetSession],
    project_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<String>, SupervisorError> {
    let digests = super::project_digest::build(pool, sessions, None, now).await?;
    let Some(digest) = digests.into_iter().find(|d| d.project_id == project_id) else {
        return Ok(None);
    };
    let mut picture = format!(
        "{PICTURE_HEADER}: {} (read {})\nLive:\n{}\n\n{}",
        digest.name,
        now.format("%Y-%m-%d %H:%M UTC"),
        digest.text.trim_end(),
        render_block(pool, project_id).await?
    );
    let closed = recently_closed(pool, project_id, PICTURE_CLOSED_DAYS, now).await?;
    if !closed.is_empty() {
        picture.push_str(&format!("\nClosed in the last {PICTURE_CLOSED_DAYS} days:"));
        for entry in closed {
            picture.push_str(&format!(
                "\nR{} [{}|{}|{}] {}",
                entry.id,
                entry.kind.as_str(),
                entry.close_reason.map_or("closed", CloseReason::as_str),
                entry.closed_at.unwrap_or(now).format("%Y-%m-%d"),
                one_line(&entry.text)
            ));
        }
    }
    if picture.chars().count() > MAX_PICTURE_CHARS {
        picture = picture.chars().take(MAX_PICTURE_CHARS - 1).collect();
        picture.push('…');
    }
    Ok(Some(picture))
}

fn parts<'a>((left, right): (&'a str, &'a str)) -> Option<(&'a str, &'a str)> {
    let (left, right) = (left.trim(), right.trim());
    (!left.is_empty() && !right.is_empty()).then_some((left, right))
}

struct Valid {
    kind: Kind,
    source: Source,
    text: String,
    evidence: Vec<String>,
    evidence_key: Option<String>,
    follow_up_at: Option<DateTime<Utc>>,
}

fn validate(entry: &NewEntry<'_>, origin: Origin) -> Result<Valid, SupervisorError> {
    let kind = Kind::parse(entry.kind)?;
    let source = Source::parse(entry.source)?;
    if source == Source::Owner && origin != Origin::OwnerAuthored {
        return Err(SupervisorError::Invalid(
            "an owner entry needs the owner's own message".to_string(),
        ));
    }
    let text = entry.text.trim();
    if text.is_empty() {
        return Err(SupervisorError::Invalid(
            "record text is required".to_string(),
        ));
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(SupervisorError::Invalid(format!(
            "record text exceeds {MAX_TEXT_CHARS} characters"
        )));
    }
    if text.chars().any(|c| c.is_control() && c != '\n') {
        return Err(SupervisorError::Invalid(
            "record text has control characters".to_string(),
        ));
    }
    if entry.evidence.len() > MAX_EVIDENCE_REFS {
        return Err(SupervisorError::Invalid(format!(
            "a record entry carries at most {MAX_EVIDENCE_REFS} evidence refs"
        )));
    }
    let mut evidence = Vec::with_capacity(entry.evidence.len());
    for raw in entry.evidence {
        let reference = raw.trim();
        if reference.is_empty()
            || reference.chars().count() > MAX_EVIDENCE_REF_CHARS
            || reference.chars().any(char::is_control)
        {
            return Err(SupervisorError::Invalid(format!(
                "evidence ref {raw:?} is empty, too long or has control characters"
            )));
        }
        evidence.push(reference.to_string());
    }
    let key = evidence.first().and_then(|first| evidence_key(first));
    Ok(Valid {
        kind,
        source,
        text: text.to_string(),
        evidence,
        evidence_key: key,
        follow_up_at: entry.follow_up_at,
    })
}

async fn insert(
    conn: &mut SqliteConnection,
    project_id: &str,
    valid: &Valid,
    now: DateTime<Utc>,
) -> Result<i64, SupervisorError> {
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_projects
                        WHERE project_id = ?)",
    )
    .bind(project_id)
    .fetch_one(&mut *conn)
    .await?;
    if !known {
        return Err(SupervisorError::NotFound {
            kind: "project",
            id: project_id.to_string(),
        });
    }
    let at = stamp(now);
    let id = sqlx::query(
        "INSERT INTO supervisor_project_record(project_id, kind, text, source, evidence_json,
             evidence_key, observed_at, follow_up_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(project_id)
    .bind(valid.kind.as_str())
    .bind(valid.text.as_str())
    .bind(valid.source.as_str())
    .bind(serde_json::Value::from(valid.evidence.clone()).to_string())
    .bind(valid.evidence_key.as_deref())
    .bind(at.as_str())
    .bind(valid.follow_up_at.map(stamp))
    .bind(at.as_str())
    .bind(at.as_str())
    .execute(&mut *conn)
    .await?
    .last_insert_rowid();
    Ok(id)
}

/// Fails unless `id` is an open entry of `project_id`; another project's entry is not found.
async fn require_open(
    conn: &mut SqliteConnection,
    project_id: &str,
    id: i64,
) -> Result<(), SupervisorError> {
    let closed_at: Option<Option<String>> = sqlx::query_scalar(
        "SELECT closed_at FROM supervisor_project_record
          WHERE id = ? AND project_id = ?",
    )
    .bind(id)
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await?;
    match closed_at {
        None => Err(SupervisorError::NotFound {
            kind: "record entry",
            id: format!("R{id}"),
        }),
        Some(Some(_)) => Err(SupervisorError::Invalid(format!("R{id} is already closed"))),
        Some(None) => Ok(()),
    }
}

async fn mark_closed(
    conn: &mut SqliteConnection,
    id: i64,
    reason: CloseReason,
    superseded_by: Option<i64>,
    now: DateTime<Utc>,
) -> Result<(), SupervisorError> {
    let at = stamp(now);
    sqlx::query(
        "UPDATE supervisor_project_record
            SET closed_at = ?, close_reason = ?, superseded_by = ?, updated_at = ?
          WHERE id = ? AND closed_at IS NULL",
    )
    .bind(at.as_str())
    .bind(reason.as_str())
    .bind(superseded_by)
    .bind(at.as_str())
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

type EntryRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

fn entry_from(row: EntryRow) -> Result<Entry, SupervisorError> {
    let (
        id,
        project_id,
        kind,
        text,
        source,
        evidence_json,
        evidence_key,
        observed_at,
        follow_up_at,
        closed_at,
        close_reason,
        superseded_by,
    ) = row;
    let evidence: Vec<String> = serde_json::from_str(&evidence_json)
        .map_err(|error| SupervisorError::Invalid(format!("R{id} evidence: {error}")))?;
    Ok(Entry {
        id,
        project_id,
        kind: Kind::parse(&kind)?,
        text,
        source: Source::parse(&source)?,
        evidence,
        evidence_key,
        observed_at: parse_stamp(id, &observed_at)?,
        follow_up_at: follow_up_at.map(|at| parse_stamp(id, &at)).transpose()?,
        closed_at: closed_at.map(|at| parse_stamp(id, &at)).transpose()?,
        close_reason: close_reason
            .as_deref()
            .map(CloseReason::parse)
            .transpose()?,
        superseded_by,
    })
}

/// One fixed timestamp form, so stored times order and compare as text.
fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_stamp(id: i64, value: &str) -> Result<DateTime<Utc>, SupervisorError> {
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|error| SupervisorError::Invalid(format!("R{id} time {value:?}: {error}")))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::supervisor::{create_project, ensure_identity};

    struct Fixture {
        pool: SqlitePool,
        x: String,
        y: String,
    }

    impl Fixture {
        async fn add(&self, new: NewEntry<'_>, at: DateTime<Utc>) -> i64 {
            add(&self.pool, &new, Origin::Hub, at).await.unwrap()
        }
    }

    async fn fixture() -> Fixture {
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, "desktop:owner").await.unwrap();
        let sid = identity.supervisor_id;
        let x = create_project(&pool, &sid, "x", "github.com/example/x")
            .await
            .unwrap();
        let y = create_project(&pool, &sid, "y", "github.com/example/y")
            .await
            .unwrap();
        Fixture {
            pool,
            x: x.project_id,
            y: y.project_id,
        }
    }

    fn day(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, 9, 0, 0).unwrap()
    }

    fn entry<'a>(
        project_id: &'a str,
        kind: &'a str,
        text: &'a str,
        evidence: &'a [String],
    ) -> NewEntry<'a> {
        NewEntry {
            project_id,
            kind,
            text,
            source: "observed",
            evidence,
            follow_up_at: None,
        }
    }

    async fn rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_project_record")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn closed_like(f: &Fixture, kind: Kind, text: &str, key: Option<&str>) -> bool {
        is_closed_like(&f.pool, &f.x, kind, text, key, day(3))
            .await
            .unwrap()
    }

    fn unknown_kind(error: SupervisorError) -> &'static str {
        match error {
            SupervisorError::Unknown { kind, .. } => kind,
            other => panic!("expected an unknown value, got {other:?}"),
        }
    }

    fn not_found(error: SupervisorError) -> &'static str {
        match error {
            SupervisorError::NotFound { kind, .. } => kind,
            other => panic!("expected not found, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_closed_entry_leaves_the_open_block() {
        let f = fixture().await;
        let pr = vec!["pr:ex/x#12".to_string()];
        let done = f
            .add(entry(&f.x, "goal", "Ship the record", &[]), day(1))
            .await;
        let open = f
            .add(entry(&f.x, "risk", "CI on\nPR 12  red", &pr), day(2))
            .await;
        close(&f.pool, &f.x, done, CloseReason::Done, day(3))
            .await
            .unwrap();

        let block = render_block(&f.pool, &f.x).await.unwrap();
        let line = format!("R{open} [risk|observed|2026-12-02] CI on PR 12 red (pr:ex/x#12)");
        assert_eq!(block, format!("{BLOCK_HEADER}\n{line}"));
        assert!(!block.contains(&format!("R{done} ")));
        let closed = recently_closed(&f.pool, &f.x, 7, day(3)).await.unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, done);
        assert_eq!(closed[0].close_reason, Some(CloseReason::Done));
        assert_eq!(render_block(&f.pool, &f.y).await.unwrap(), BLOCK_HEADER);
    }

    #[tokio::test]
    async fn an_unknown_kind_writes_nothing() {
        let f = fixture().await;
        let chore = entry(&f.x, "chore", "Tidy up", &[]);
        let error = add(&f.pool, &chore, Origin::Hub, day(1)).await.unwrap_err();
        assert_eq!(unknown_kind(error), "record kind");
        assert_eq!(rows(&f.pool).await, 0);
    }

    #[tokio::test]
    async fn an_unknown_source_or_an_unproven_owner_writes_nothing() {
        let f = fixture().await;
        let guessed = NewEntry {
            source: "guessed",
            ..entry(&f.x, "note", "A note", &[])
        };
        let error = add(&f.pool, &guessed, Origin::Hub, day(1))
            .await
            .unwrap_err();
        assert_eq!(unknown_kind(error), "record source");

        let owner = NewEntry {
            source: "owner",
            ..entry(&f.x, "decision", "Keep the old API", &[])
        };
        let error = add(&f.pool, &owner, Origin::Hub, day(1)).await.unwrap_err();
        assert!(matches!(error, SupervisorError::Invalid(_)), "{error:?}");
        assert_eq!(rows(&f.pool).await, 0);

        let id = add(&f.pool, &owner, Origin::OwnerAuthored, day(1))
            .await
            .unwrap();
        let open = open_entries(&f.pool, &f.x).await.unwrap();
        assert_eq!((open[0].id, open[0].source), (id, Source::Owner));
    }

    #[tokio::test]
    async fn invalid_text_evidence_or_project_writes_nothing() {
        let f = fixture().await;
        let long = "a".repeat(MAX_TEXT_CHARS + 1);
        let many: Vec<String> = (0..=MAX_EVIDENCE_REFS)
            .map(|n| format!("goal:{n}"))
            .collect();
        let blank = vec!["  ".to_string()];
        for bad in [
            entry(&f.x, "note", "   ", &[]),
            entry(&f.x, "note", &long, &[]),
            entry(&f.x, "note", "bell\u{7}", &[]),
            entry(&f.x, "note", "fine", &many),
            entry(&f.x, "note", "fine", &blank),
        ] {
            let error = add(&f.pool, &bad, Origin::Hub, day(1)).await.unwrap_err();
            assert!(matches!(error, SupervisorError::Invalid(_)), "{error:?}");
        }
        let stray = entry("no-such-project", "note", "fine", &[]);
        let error = add(&f.pool, &stray, Origin::Hub, day(1)).await.unwrap_err();
        assert_eq!(not_found(error), "project");
        assert_eq!(rows(&f.pool).await, 0);
    }

    #[tokio::test]
    async fn supersede_closes_the_old_entry_and_links_the_replacement() {
        let f = fixture().await;
        let old = f
            .add(entry(&f.x, "decision", "Use plan A", &[]), day(1))
            .await;
        let plan_b = entry(&f.x, "decision", "Use plan B", &[]);
        let new = supersede(&f.pool, old, &plan_b, Origin::Hub, day(2))
            .await
            .unwrap();

        let open = open_entries(&f.pool, &f.x).await.unwrap();
        assert_eq!(open.iter().map(|e| e.id).collect::<Vec<_>>(), [new]);
        let closed = recently_closed(&f.pool, &f.x, 7, day(2)).await.unwrap();
        assert_eq!(closed[0].id, old);
        assert_eq!(closed[0].text, "Use plan A");
        assert_eq!(closed[0].close_reason, Some(CloseReason::Superseded));
        assert_eq!(closed[0].superseded_by, Some(new));
        assert_eq!(closed[0].closed_at, Some(day(2)));

        let before = rows(&f.pool).await;
        let plan_c = entry(&f.x, "decision", "Use plan C", &[]);
        let again = supersede(&f.pool, old, &plan_c, Origin::Hub, day(3))
            .await
            .unwrap_err();
        assert!(matches!(again, SupervisorError::Invalid(_)), "{again:?}");
        let elsewhere = entry(&f.y, "decision", "Use plan C", &[]);
        let error = supersede(&f.pool, new, &elsewhere, Origin::Hub, day(3))
            .await
            .unwrap_err();
        assert_eq!(not_found(error), "record entry");
        assert_eq!(rows(&f.pool).await, before);
    }

    #[tokio::test]
    async fn closing_twice_another_projects_entry_or_as_superseded_is_refused() {
        let f = fixture().await;
        let id = f
            .add(entry(&f.x, "blocker", "Waiting on keys", &[]), day(1))
            .await;
        let error = close(&f.pool, &f.y, id, CloseReason::Done, day(2))
            .await
            .unwrap_err();
        assert_eq!(not_found(error), "record entry");
        let error = close(&f.pool, &f.x, id, CloseReason::Superseded, day(2))
            .await
            .unwrap_err();
        assert!(matches!(error, SupervisorError::Invalid(_)), "{error:?}");
        assert_eq!(open_entries(&f.pool, &f.x).await.unwrap().len(), 1);

        close(&f.pool, &f.x, id, CloseReason::Declined, day(2))
            .await
            .unwrap();
        let error = close(&f.pool, &f.x, id, CloseReason::Done, day(3))
            .await
            .unwrap_err();
        assert!(matches!(error, SupervisorError::Invalid(_)), "{error:?}");
        let closed = recently_closed(&f.pool, &f.x, 7, day(3)).await.unwrap();
        assert_eq!(closed[0].close_reason, Some(CloseReason::Declined));
        assert_eq!(closed[0].closed_at, Some(day(2)));
    }

    #[tokio::test]
    async fn open_entries_are_newest_first_and_capped() {
        let f = fixture().await;
        let total = MAX_LISTED + 5;
        let mut ids = Vec::new();
        for n in 0..total {
            let text = format!("note {n}");
            let at = day(1) + Duration::minutes(n as i64);
            ids.push(f.add(entry(&f.x, "note", &text, &[]), at).await);
        }
        f.add(entry(&f.y, "note", "elsewhere", &[]), day(9)).await;

        let open = open_entries(&f.pool, &f.x).await.unwrap();
        let newest: Vec<i64> = ids.iter().rev().take(MAX_LISTED).copied().collect();
        assert_eq!(open.iter().map(|e| e.id).collect::<Vec<_>>(), newest);
        assert_eq!(open[0].text, format!("note {}", total - 1));
    }

    #[tokio::test]
    async fn a_reworded_finding_on_the_same_evidence_counts_as_closed() {
        let f = fixture().await;
        let refs = vec!["PR:Example/X#0012".to_string(), "goal:abc".to_string()];
        let id = f
            .add(entry(&f.x, "blocker", "PR 12 fails CI.", &refs), day(1))
            .await;
        let open = open_entries(&f.pool, &f.x).await.unwrap();
        assert_eq!(open[0].evidence_key.as_deref(), Some("pr:example/x#12"));
        close(&f.pool, &f.x, id, CloseReason::Done, day(2))
            .await
            .unwrap();

        let pr12 = evidence_key("pr:example/x#12");
        let key = pr12.as_deref();
        let same_ref = closed_like(&f, Kind::Blocker, "Checks on #12 still fail", key).await;
        let same_text = closed_like(&f, Kind::Blocker, "pr 12 FAILS ci", None).await;
        let other_kind = closed_like(&f, Kind::Risk, "Checks on #12 still fail", key).await;
        let other = closed_like(&f, Kind::Blocker, "Another problem", Some("pr:ex/x#13")).await;
        let unrelated = closed_like(&f, Kind::Blocker, "Another problem", None).await;
        assert!(same_ref && same_text);
        assert!(!other_kind && !other && !unrelated);
        let elsewhere = is_closed_like(&f.pool, &f.y, Kind::Blocker, "x", key, day(3)).await;
        assert!(!elsewhere.unwrap());
    }

    #[tokio::test]
    async fn a_closed_entry_stops_counting_after_thirty_days() {
        let f = fixture().await;
        let goal = vec!["goal:G1".to_string()];
        let id = f
            .add(entry(&f.x, "risk", "Disk is filling", &goal), day(1))
            .await;
        close(&f.pool, &f.x, id, CloseReason::Done, day(2))
            .await
            .unwrap();
        let g1 = evidence_key("goal:g1");
        let key = g1.as_deref();

        let last = day(2) + Duration::days(CLOSED_LIKE_DAYS);
        let in_window = is_closed_like(&f.pool, &f.x, Kind::Risk, "x", key, last).await;
        let after = last + Duration::minutes(1);
        let expired = is_closed_like(&f.pool, &f.x, Kind::Risk, "x", key, after).await;
        assert!(in_window.unwrap());
        assert!(!expired.unwrap());

        let week = day(2) + Duration::days(7);
        let kept = recently_closed(&f.pool, &f.x, 7, week).await.unwrap();
        assert_eq!(kept.len(), 1);
        let later = week + Duration::days(1);
        let dropped = recently_closed(&f.pool, &f.x, 7, later).await.unwrap();
        assert!(dropped.is_empty());
    }

    fn key(raw: &str) -> String {
        evidence_key(raw).unwrap_or_default()
    }

    #[test]
    fn evidence_keys_normalize_the_known_shapes_only() {
        assert_eq!(key(" Session: Host-A / s1 "), "session:host-a/s1");
        assert_eq!(key("goal:ABC-1"), "goal:abc-1");
        assert_eq!(key("pr:Org/Repo#007"), "pr:org/repo#7");
        assert_eq!(key("branch:x/Feature/One"), "branch:x/Feature/One");
        for raw in ["", "goal:", "pr:a/b", "pr:a/b#x", "session:h", "url:x"] {
            assert!(evidence_key(raw).is_none(), "{raw}");
        }
        assert_eq!(normalize_text(" PR #12: fails! "), "pr 12 fails");
    }
    fn wake_reply(block: &str) -> String {
        format!("[risk] CI on PR 12 is red\n\n```ferryx-record\n{block}\n```\n")
    }

    async fn open_ids(f: &Fixture, project: &str) -> Vec<i64> {
        open_entries(&f.pool, project)
            .await
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect()
    }

    #[tokio::test]
    async fn a_wake_reply_records_and_hides_its_block() {
        let f = fixture().await;
        let reply = wake_reply(
            r#"{"add":[{"kind":"risk","text":"CI on PR 12 is red","source":"observed","evidence":["pr:ex/x#12"],"followUpAt":"2026-12-04T09:00:00Z"}]}"#,
        );
        let (text, directives) = take_directives(&reply);
        assert_eq!(text, "[risk] CI on PR 12 is red");
        let applied = apply(&f.pool, &f.x, &directives.unwrap(), day(3))
            .await
            .unwrap();
        assert_eq!(applied.added.len(), 1);
        let open = open_entries(&f.pool, &f.x).await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(
            (open[0].kind, open[0].source),
            (Kind::Risk, Source::Observed)
        );
        assert_eq!(open[0].follow_up_at, Some(day(4)));
        assert_eq!(open[0].evidence_key.as_deref(), Some("pr:ex/x#12"));

        let close = format!(
            r#"{{"close":[{{"id":"R{}","reason":"done"}}]}}"#,
            open[0].id
        );
        let (_, directives) = take_directives(&wake_reply(&close));
        let applied = apply(&f.pool, &f.x, &directives.unwrap(), day(4))
            .await
            .unwrap();
        assert_eq!(applied.closed, [open[0].id]);
        assert!(open_ids(&f, &f.x).await.is_empty());
        assert_eq!(strip_record_blocks("plain reply"), "plain reply");
    }

    #[tokio::test]
    async fn a_malformed_block_changes_nothing() {
        let f = fixture().await;
        let valid = r#"{"add":[{"kind":"note","text":"n","source":"observed"}]}"#;
        let unknown = r#"{"add":[{"kind":"note","text":"n","source":"observed","owner":true}]}"#;
        let owner = r#"{"add":[{"kind":"note","text":"n","source":"owner"}]}"#;
        let declined = r#"{"close":[{"id":"R1","reason":"declined"}]}"#;
        let evidence = r#"{"add":[{"kind":"note","text":"n","source":"observed","evidence":["a","b","c","d","e","f"]}]}"#;
        let twice = format!("{}{}", wake_reply(valid), wake_reply(valid));
        let unclosed = format!("ok\n```ferryx-record\n{valid}\n");
        let replies = [
            wake_reply(unknown),
            wake_reply(owner),
            wake_reply(declined),
            wake_reply(evidence),
            wake_reply("not json"),
            twice,
            unclosed,
        ];
        for reply in &replies {
            let (text, directives) = take_directives(reply);
            assert!(directives.is_none(), "{reply}");
            assert!(!text.contains("ferryx-record"), "{text}");
            assert!(!text.contains("```"), "{text}");
        }
        assert_eq!(strip_record_blocks(&replies[6]), "ok");

        // A block that parses but fails the store applies none of its parts.
        let id = f
            .add(entry(&f.x, "risk", "Disk filling", &[]), day(1))
            .await;
        let mixed = format!(
            r#"{{"close":[{{"id":"R{id}","reason":"done"}}],"add":[{{"kind":"chore","text":"x","source":"observed"}}]}}"#
        );
        let (_, directives) = take_directives(&wake_reply(&mixed));
        let error = apply(&f.pool, &f.x, &directives.unwrap(), day(2))
            .await
            .unwrap_err();
        assert_eq!(unknown_kind(error), "record kind");
        assert_eq!(open_ids(&f, &f.x).await, [id]);
        assert_eq!(rows(&f.pool).await, 1);
    }

    #[tokio::test]
    async fn closing_an_id_of_another_project_is_refused() {
        let f = fixture().await;
        let theirs = f.add(entry(&f.y, "blocker", "Keys", &[]), day(1)).await;
        let block = format!(
            r#"{{"close":[{{"id":"R{theirs}","reason":"done"}}],"add":[{{"kind":"note","text":"n","source":"inferred"}}]}}"#
        );
        let (_, directives) = take_directives(&wake_reply(&block));
        let error = apply(&f.pool, &f.x, &directives.unwrap(), day(2))
            .await
            .unwrap_err();
        assert_eq!(not_found(error), "record entry");
        assert_eq!(open_ids(&f, &f.y).await, [theirs]);
        assert_eq!(rows(&f.pool).await, 1);
    }

    #[tokio::test]
    async fn a_wake_cannot_bring_back_what_the_record_closed() {
        let f = fixture().await;
        let now = day(1) + Duration::days(CLOSED_LIKE_DAYS + 1);
        let s1 = vec!["session:host-a/s1".to_string()];
        let s2 = vec!["session:host-a/s2".to_string()];
        let declined = f
            .add(entry(&f.x, "blocker", "s1 waits for input", &s1), day(1))
            .await;
        let yesterday = now - Duration::days(1);
        close(&f.pool, &f.x, declined, CloseReason::Declined, yesterday)
            .await
            .unwrap();
        let old = f
            .add(entry(&f.x, "risk", "Disk filling", &[]), day(1))
            .await;
        close(&f.pool, &f.x, old, CloseReason::Done, day(1))
            .await
            .unwrap();
        let note = f
            .add(entry(&f.x, "note", "Release on Friday", &s2), day(1))
            .await;

        // The owner declined s1: a reworded blocker on it, or a finding of another kind citing
        // it among its refs, writes nothing.
        let repeat = r#"{"add":[{"kind":"blocker","text":"s1 still waits for the owner","source":"observed","evidence":["Session: Host-A/s1"]},{"kind":"risk","text":"s1 may lose its work","source":"inferred","evidence":["pr:ex/x#9","session:host-a/s1"]}]}"#;
        let (_, directives) = take_directives(&wake_reply(repeat));
        let applied = apply(&f.pool, &f.x, &directives.unwrap(), now)
            .await
            .unwrap();
        assert_eq!(applied, Applied::default());
        assert_eq!(rows(&f.pool).await, 3);
        assert_eq!(open_ids(&f, &f.x).await, [note]);

        // An entry closed longer ago than CLOSED_LIKE_DAYS no longer holds its finding back, and a
        // replacement for an entry the same reply supersedes is added on the same evidence.
        let block = format!(
            r#"{{"close":[{{"id":"R{note}","reason":"superseded"}}],"add":[{{"kind":"risk","text":"Disk filling","source":"observed"}},{{"kind":"note","text":"Release on Monday","source":"observed","evidence":["session:host-a/s2"]}}]}}"#
        );
        let (_, directives) = take_directives(&wake_reply(&block));
        let applied = apply(&f.pool, &f.x, &directives.unwrap(), now)
            .await
            .unwrap();
        assert_eq!(applied.closed, [note]);
        assert_eq!(applied.added.len(), 2);
        let mut open = open_ids(&f, &f.x).await;
        open.sort_unstable();
        assert_eq!(open, applied.added);

        // The entry it superseded was replaced, not finished: its old wording comes back as a
        // later update instead of being held back.
        let again = r#"{"add":[{"kind":"note","text":"release on FRIDAY!","source":"observed"}]}"#;
        let (_, directives) = take_directives(&wake_reply(again));
        let applied = apply(&f.pool, &f.x, &directives.unwrap(), now)
            .await
            .unwrap();
        assert_eq!(applied.added.len(), 1);
        assert_eq!(rows(&f.pool).await, 6);
    }

    #[tokio::test]
    async fn a_supersede_chain_on_one_evidence_key_keeps_its_newest_link() {
        let f = fixture().await;
        let s2 = vec!["session:host-a/s2".to_string()];
        let r1 = f
            .add(entry(&f.x, "note", "Release on Friday", &s2), day(1))
            .await;
        let supersede = |id: i64, text: &str| {
            format!(
                r#"{{"close":[{{"id":"R{id}","reason":"superseded"}}],"add":[{{"kind":"note","text":"{text}","source":"observed","evidence":["session:host-a/s2"]}}]}}"#
            )
        };

        // Wake A replaces R1 with R2 on s2.
        let (_, directives) = take_directives(&wake_reply(&supersede(r1, "Release on Monday")));
        let a = apply(&f.pool, &f.x, &directives.unwrap(), day(2))
            .await
            .unwrap();
        assert_eq!(a.closed, [r1]);
        assert_eq!(a.added.len(), 1);
        let r2 = a.added[0];

        // Wake B replaces R2 with R3 on the same key, well within CLOSED_LIKE_DAYS of R1's close:
        // the superseded R1 does not hold R3 back, so the update is not lost.
        let (_, directives) = take_directives(&wake_reply(&supersede(r2, "Release on Tuesday")));
        let b = apply(&f.pool, &f.x, &directives.unwrap(), day(3))
            .await
            .unwrap();
        assert_eq!(b.closed, [r2]);
        assert_eq!(b.added.len(), 1);
        let r3 = b.added[0];
        assert_eq!(open_ids(&f, &f.x).await, [r3]);
        assert_eq!(rows(&f.pool).await, 3);

        // Finishing the newest link still closes the item on s2: a reworded note is not raised.
        close(&f.pool, &f.x, r3, CloseReason::Done, day(4))
            .await
            .unwrap();
        let again = r#"{"add":[{"kind":"note","text":"Release slips again","source":"observed","evidence":["session:host-a/s2"]}]}"#;
        let (_, directives) = take_directives(&wake_reply(again));
        let applied = apply(&f.pool, &f.x, &directives.unwrap(), day(5))
            .await
            .unwrap();
        assert!(applied.added.is_empty());
        assert!(open_ids(&f, &f.x).await.is_empty());
        assert_eq!(rows(&f.pool).await, 3);
    }

    #[tokio::test]
    async fn the_owner_closes_an_item_by_naming_it() {
        let f = fixture().await;
        let a = f
            .add(entry(&f.x, "risk", "Disk filling", &[]), day(1))
            .await;
        let b = f.add(entry(&f.y, "blocker", "Keys", &[]), day(1)).await;
        let c = f.add(entry(&f.x, "note", "Later", &[]), day(1)).await;

        // Only a close word that governs an id list directly closes it: a question, a negation,
        // a conditional, a lowercase id or a close word aimed at something else closes nothing.
        let nothing = [
            format!("R{a} 어떻게 됐나"),
            format!("R{a} 끝났나"),
            format!("R{a} 해결됐냐"),
            format!("R{a} 끝났을까"),
            format!("R{a} 끝났는지"),
            format!("R{a} 끝났죠"),
            format!("R{a} 해결됐지요"),
            format!("R{a} 끝났습니까"),
            format!("R{a} 무시할까요"),
            format!("R{a} 어떻게 됐어?"),
            format!("R{a} 어떻게 됐어"),
            format!("R{a} 해결됐어?"),
            format!("R{a} 해결됐니"),
            format!("R{a} 끝났나요"),
            format!("R{a} 무시할까"),
            format!("R{a} 무시하지 마"),
            format!("R{a} 무시하지마"),
            format!("R{a}는 무시 말고 봐줘"),
            format!("R{a} 아직 안 끝났어"),
            format!("R{a} 해결 안됐어"),
            format!("R{a} 해결해줘"),
            format!("R{a} 됐어?"),
            format!("what about R{a}?"),
            format!("is R{a} done"),
            format!("is R{a} done?"),
            format!("R{a} is not done"),
            format!("R{a} isn't done yet"),
            format!("don't ignore R{a}"),
            format!("never dismiss R{a}."),
            format!("r{a} 무시해"),
            format!("r{c} 무시"),
            format!("r{a} is done"),
            format!("r{a} and R{c} are done"),
            format!("PR{a} done"),
            format!("R{a}0 무시해"),
            format!("R{a} 끝났으면 알려줘"),
            format!("R{a} 해결했으면 좋겠어"),
            format!("R{a} 끝났을 때 알려줘"),
            format!("R{a} 무시하거든 알려줘"),
            format!("R{a} 해결됐기를 바라"),
            format!("R{a} 끝나면, R{c} 무시해"),
            format!("R{a} 무시해, 다음 릴리즈 나오면"),
            format!("tell me when R{a} is done"),
            format!("let me know once R{a} is resolved"),
            format!("once R{a} is done, ignore R{c}"),
            format!("R{a} is done once #42 merges"),
            format!("Ignore R{a} if CI passes"),
            format!("Ignore R{a} until Friday"),
            format!("R{c} depends on R{a} which is done"),
            format!("R{c} needs R{a} done"),
            format!("R{a} is done, ignore R{c}"),
            format!("ignore R{c}, R{a} is done"),
            format!("R{a} 무시하고 R{c} 먼저 해"),
            format!("R{a} 무시하고 R{c} 무시해"),
            format!("Ignore R{a} and look at R{c} first"),
            format!("Ignore R{a}, R{c} matters more"),
            format!("Dismiss R{a}, R{c} needs work"),
            format!("Ignore the lint warnings in R{a}"),
            format!("R{a}에서 flaky 테스트는 무시하고 고쳐"),
            format!("R{a}: ignore the flaky test and retry"),
            "where is ferryx at?".to_string(),
            "how are you".to_string(),
            "무시해".to_string(),
        ];
        for text in &nothing {
            assert!(
                owner_close(&f.pool, text, day(2)).await.unwrap().is_empty(),
                "{text}"
            );
        }
        assert_eq!(open_ids(&f, &f.x).await.len(), 2);

        let lines = owner_close(&f.pool, &format!("R{a} 무시해"), day(2))
            .await
            .unwrap();
        assert_eq!(lines, [format!("Owner closed R{a} (declined).")]);
        let lines = owner_close(&f.pool, &format!("R{b} and R{c} are done"), day(2))
            .await
            .unwrap();
        assert_eq!(
            lines,
            [
                format!("Owner closed R{b} (done)."),
                format!("Owner closed R{c} (done).")
            ]
        );
        let closed = recently_closed(&f.pool, &f.x, 7, day(2)).await.unwrap();
        let reasons: Vec<_> = closed.iter().map(|e| (e.id, e.close_reason)).collect();
        assert!(
            reasons.contains(&(a, Some(CloseReason::Declined))),
            "{reasons:?}"
        );
        assert!(
            reasons.contains(&(c, Some(CloseReason::Done))),
            "{reasons:?}"
        );
        // A replay of the same message closes nothing again.
        let again = owner_close(&f.pool, &format!("R{a} 무시해"), day(3))
            .await
            .unwrap();
        assert!(again.is_empty());
        let message = owner_turn_message(&f.pool, &format!("R{a} 무시해"), "hi", day(3)).await;
        assert_eq!(message, "hi");
    }

    /// Each allowed shape closes the id list its close word governs, and only that list; a second
    /// sentence is judged on its own.
    #[tokio::test]
    async fn an_owner_close_binds_only_the_id_list_it_governs() {
        let f = fixture().await;
        let mut ids = Vec::new();
        for text in [
            "a", "b", "c", "d", "e", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
        ] {
            ids.push(f.add(entry(&f.x, "risk", text, &[]), day(1)).await);
        }
        let &[a, b, c, d, e, g, h, i, j, k, l, m, n, o, p] = ids.as_slice() else {
            unreachable!()
        };
        let cases: [(String, &[(i64, &str)]); 10] = [
            (format!("R{a} 무시해"), &[(a, "declined")]),
            (format!("R{b} 끝났어"), &[(b, "done")]),
            (format!("R{c} is done"), &[(c, "done")]),
            (format!("Ignore R{d}"), &[(d, "declined")]),
            (
                format!("ignore R{e} and R{g}"),
                &[(e, "declined"), (g, "declined")],
            ),
            (format!("R{h}, R{i} done"), &[(h, "done"), (i, "done")]),
            (
                format!("R{j}랑 R{k} 무시해"),
                &[(j, "declined"), (k, "declined")],
            ),
            (format!("Dismiss R{l}."), &[(l, "declined")]),
            (format!("R{m}와 R{o} 끝났어"), &[(m, "done"), (o, "done")]),
            (format!("R{n} 무시해. R{p}는 계속해"), &[(n, "declined")]),
        ];
        for (text, expected) in &cases {
            let lines = owner_close(&f.pool, text, day(2)).await.unwrap();
            let expected: Vec<String> = expected
                .iter()
                .map(|(id, reason)| format!("Owner closed R{id} ({reason})."))
                .collect();
            assert_eq!(lines, expected, "{text}");
        }
        assert_eq!(open_ids(&f, &f.x).await, [p]);
    }

    /// Each sentence closes with the reason of its own close word, and a question in another
    /// sentence does not stop it.
    #[tokio::test]
    async fn owner_statements_close_with_their_own_reason() {
        let f = fixture().await;
        let mut ids = Vec::new();
        for text in ["a", "b", "c", "d", "e", "g", "h"] {
            ids.push(f.add(entry(&f.x, "risk", text, &[]), day(1)).await);
        }
        let &[a, b, c, d, e, g, h] = ids.as_slice() else {
            unreachable!()
        };
        let cases: [(String, &[(i64, &str)]); 5] = [
            (
                format!("R{a} is done. Ignore R{b}!"),
                &[(a, "done"), (b, "declined")],
            ),
            (format!("R{c} 해결됐어"), &[(c, "done")]),
            (format!("R{d} 됐어"), &[(d, "declined")]),
            (format!("R{e} is not needed"), &[(e, "declined")]),
            (format!("R{g} 어떻게 됐어?\nR{h} 끝났어."), &[(h, "done")]),
        ];
        for (text, expected) in &cases {
            let lines = owner_close(&f.pool, text, day(2)).await.unwrap();
            let expected: Vec<String> = expected
                .iter()
                .map(|(id, reason)| format!("Owner closed R{id} ({reason})."))
                .collect();
            assert_eq!(lines, expected, "{text}");
        }
        assert_eq!(open_ids(&f, &f.x).await, [g]);
    }

    #[tokio::test]
    async fn an_owner_message_naming_a_project_gets_its_picture() {
        let f = fixture().await;
        let open = f
            .add(entry(&f.x, "risk", "Disk filling", &[]), day(2))
            .await;
        let done = f.add(entry(&f.x, "goal", "Ship it", &[]), day(1)).await;
        close(&f.pool, &f.x, done, CloseReason::Done, day(2))
            .await
            .unwrap();
        let long = "z".repeat(MAX_TEXT_CHARS - 1);
        for n in 0..3 {
            f.add(entry(&f.x, "note", &format!("{n}{long}"), &[]), day(1))
                .await;
        }

        assert_eq!(
            named_projects(&f.pool, "where is X at?").await.unwrap(),
            std::slice::from_ref(&f.x)
        );
        assert_eq!(named_projects(&f.pool, "x and Y").await.unwrap().len(), 2);
        for text in ["x-ray", "xy", "nothing here"] {
            assert!(
                named_projects(&f.pool, text).await.unwrap().is_empty(),
                "{text}"
            );
        }

        let picture = project_picture(&f.pool, &[], &f.x, day(2))
            .await
            .unwrap()
            .unwrap();
        assert!(
            picture.starts_with(&format!("{PICTURE_HEADER}: x")),
            "{picture}"
        );
        assert!(picture.contains(BLOCK_HEADER), "{picture}");
        assert!(
            picture.contains(&format!("R{open} [risk|observed|2026-12-02]")),
            "{picture}"
        );
        assert_eq!(picture.chars().count(), MAX_PICTURE_CHARS);
        let short = {
            let f = fixture().await;
            let id = f.add(entry(&f.x, "goal", "Ship it", &[]), day(1)).await;
            close(&f.pool, &f.x, id, CloseReason::Declined, day(2))
                .await
                .unwrap();
            let picture = project_picture(&f.pool, &[], &f.x, day(3))
                .await
                .unwrap()
                .unwrap();
            assert!(
                picture.contains(&format!("R{id} [goal|declined|2026-12-02] Ship it")),
                "{picture}"
            );
            picture
        };
        assert!(short.chars().count() < MAX_PICTURE_CHARS);
        assert!(project_picture(&f.pool, &[], "nope", day(2))
            .await
            .unwrap()
            .is_none());
    }
}
